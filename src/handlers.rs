// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! HTTP surface for Serv8:Catalog (`DESIGN.md` section 4).
//!
//! Three evaluation endpoints are the load-bearing part of this surface: the
//! commitment resolver, the escalation plan, and the deadline helper. Every
//! consumer of a deadline uses the last one, so no other service reimplements
//! calendar arithmetic.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

use serv8::catalog::contracts::{events, Metric, RequestType, TargetUnit};

use crate::domain::TicketSnapshot;
use crate::store;

/// Shared handler state.
#[derive(Clone)]
pub struct AppState {
    /// The capped pool, owned by the shell.
    pub pool: PgPool,
    /// The ShellConfig, needed for token verification.
    pub shell_config: Arc<sentin8::shell::ShellConfig>,
    /// Workload registry for the certificate-first path.
    pub workload_registry: sentin8::auth::workload_registry::WorkloadMap,
    /// The Shield policy engine.
    pub policy: Arc<sentin8::shield::PolicyEngine>,
    /// The shared policy admin surface.
    pub admin: sentin8::shield::admin::SharedAdminState,
    /// The endpoints of the services the retirement guard asks about.
    ///
    /// Keyed by service identity. A missing key means that owner is not
    /// deployed, which is the conformance posture: the guard then skips that
    /// check rather than refusing every retirement.
    pub owner_endpoints: std::collections::HashMap<&'static str, String>,
    /// A client for the retirement checks and the holiday feed.
    ///
    /// Its own client rather than a shared one: both calls are administrator
    /// actions with a short timeout, which is not what the hot read paths want.
    pub http: reqwest::Client,
}

impl sentin8::shield::admin::HasPolicyAdmin for AppState {
    fn policy_admin(&self) -> &sentin8::shield::admin::SharedAdminState {
        &self.admin
    }
}

/// Standard database error mapping - never leaks SQL internals.
pub(crate) fn err_db<E>(e: E) -> (StatusCode, String)
where
    E: std::fmt::Display,
{
    // The wire response must not leak SQL internals, but a generic 500 with no
    // log is unoperable: the operator gets "database error" and no way to find
    // out which statement failed. The detail goes to the service log.
    tracing::error!(error = %e, "database error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "database error".to_string(),
    )
}

/// Liveness probe.
#[utoipa::path(get, path = "/v1/health", tag = "health",
    responses((status = 200, description = "Service is alive")))]
pub async fn health() -> Json<serde_json::Value> {
    // Report the build identity so captain's VERSION column is
    // populated and an operator can verify WHICH binary runs
    // (sentin8-build-info README §2). `id()` is version+git-hash;
    // `build_hash()` is the raw hash captain collapses against.
    Json(serde_json::json!({
        "status": "ok",
        "service": "serv8:catalog",
        "version": sentin8::build_info::id(),
        "build": sentin8::build_info::build_hash(),
    }))
}

// ---------------------------------------------------------------------------
// Catalogue items
// ---------------------------------------------------------------------------

/// A catalogue item as the API exposes it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ItemView {
    /// The item.
    pub id: Uuid,
    /// Its stable code, unique per environment.
    pub code: String,
    /// Its display name.
    pub name: String,
    /// `pipeline`, `live` or `retired`.
    pub lifecycle: String,
    /// The group accountable for the service.
    pub owner_group: Option<String>,
    /// The service family parent.
    pub parent_id: Option<Uuid>,
}

/// The item list query.
#[derive(Debug, Deserialize)]
pub struct ItemQuery {
    /// Filter to one lifecycle state.
    pub state: Option<String>,
}

/// List catalogue items. `?state=live` is the documented boot snapshot every
/// consumer uses.
#[utoipa::path(get, path = "/v1/items", tag = "items",
    params(("state" = Option<String>, Query, description = "Lifecycle filter")),
    responses((status = 200, description = "Catalogue items")),
    security(("serv8:catalog:item:read" = [])))]
pub async fn list_items(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ItemQuery>,
) -> Result<Json<Vec<ItemView>>, (StatusCode, String)> {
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
    let rows = store::list_items(&mut conn, env_id, q.state.as_deref())
        .await
        .map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(
        rows.into_iter()
            .map(|i| ItemView {
                id: i.id,
                code: i.code,
                name: i.name,
                lifecycle: i.lifecycle,
                owner_group: i.owner_group,
                parent_id: i.parent_id,
            })
            .collect(),
    ))
}

/// The body for registering a catalogue item.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateItemRequest {
    /// Stable code, unique per environment.
    pub code: String,
    /// Display name.
    pub name: String,
    /// Free description.
    pub description: Option<String>,
    /// The group accountable for the service.
    pub owner_group: Option<String>,
    /// The service family parent.
    pub parent_id: Option<Uuid>,
}

/// Register a catalogue item. It starts at `pipeline`.
#[utoipa::path(post, path = "/v1/items", tag = "items",
    request_body = CreateItemRequest,
    responses(
        (status = 201, description = "Item registered at pipeline"),
        (status = 409, description = "The code is already in use"),
    ),
    security(("serv8:catalog:item:write" = [])))]
pub async fn create_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateItemRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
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

    // A transaction is REQUIRED: `set_tenant_context` sets the RLS context with
    // `set_config(..., true)` - transaction-local - so on an autocommit pooled
    // connection the context evaporates before the first statement and every
    // write violates row-level security.
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    store::set_tenant_context(&mut conn, env_id, &a)
        .await
        .map_err(err_db)?;

    let id = store::insert_item(
        &mut conn,
        env_id,
        &req.code,
        &req.name,
        req.description.as_deref(),
        req.owner_group.as_deref(),
        req.parent_id,
    )
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(ref db) if db.is_unique_violation() => (
            StatusCode::CONFLICT,
            format!("catalogue code '{}' is already in use", req.code),
        ),
        other => err_db(other),
    })?;

    let payload = serde_json::json!({ "item_id": id, "code": req.code, "lifecycle": "pipeline" });
    sentin8::bus::outbox::insert_outbox_row(
        &mut *conn,
        env_id,
        "serv8-catalog",
        events::ITEM_CREATED,
        &payload,
    )
    .await
    .map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok((StatusCode::CREATED, Json(serde_json::json!({ "id": id }))))
}

/// Advance an item's lifecycle one step.
#[utoipa::path(post, path = "/v1/items/{id}/lifecycle", tag = "items",
    params(("id" = Uuid, Path, description = "Item id")),
    responses(
        (status = 200, description = "Lifecycle advanced"),
        (status = 409, description = "Illegal lifecycle move"),
    ),
    security(("serv8:catalog:item:write" = [])))]
pub async fn advance_lifecycle(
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
        sentin8::shield::EvalTarget::new("serv8:catalog:item:write"),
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

    let Some(next) = next_lifecycle(&item.lifecycle) else {
        return Err((
            StatusCode::CONFLICT,
            "the item is retired; a retired item cannot be revived".into(),
        ));
    };

    store::advance_lifecycle(&mut conn, env_id, item_id, next)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref db) if db.is_check_violation() => (
                StatusCode::CONFLICT,
                "illegal lifecycle transition".to_string(),
            ),
            other => err_db(other),
        })?;

    let event = if next == "retired" {
        events::ITEM_RETIRED
    } else {
        events::ITEM_UPDATED
    };
    let payload = serde_json::json!({
        "item_id": item_id,
        "from": item.lifecycle,
        "to": next,
    });
    sentin8::bus::outbox::insert_outbox_row(&mut *conn, env_id, "serv8-catalog", event, &payload)
        .await
        .map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(serde_json::json!({ "lifecycle": next })))
}

fn next_lifecycle(current: &str) -> Option<&'static str> {
    match current {
        "pipeline" => Some("live"),
        "live" => Some("retired"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Commitments and targets
// ---------------------------------------------------------------------------

/// The commitments attached to an item.
#[utoipa::path(get, path = "/v1/items/{id}/contracts", tag = "commitments",
    params(("id" = Uuid, Path, description = "Item id")),
    responses((status = 200, description = "Commitments for the item")),
    security(("serv8:catalog:item:read" = [])))]
pub async fn list_contracts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(item_id): Path<Uuid>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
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
    let rows = store::list_contracts(&mut conn, env_id, item_id)
        .await
        .map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(
        rows.into_iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id,
                    "item_id": c.item_id,
                    "kind": c.kind,
                    "name": c.name,
                    "counterparty_kind": c.counterparty_kind,
                    "counterparty_id": c.counterparty_id,
                    "calendar_id": c.calendar_id,
                })
            })
            .collect(),
    ))
}

/// The body for attaching a commitment.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateCommitmentRequest {
    /// `sla`, `ola` or `uc`.
    pub kind: String,
    /// Display name.
    pub name: String,
    /// The counterparty record.
    pub counterparty_id: Option<Uuid>,
    /// The calendar the commitment operates during.
    pub calendar_id: Option<Uuid>,
}

/// Attach a commitment to an item.
///
/// The kind determines the counterparty kind, so a caller cannot attach a
/// supplier contract to a customer group.
#[utoipa::path(post, path = "/v1/items/{id}/contracts", tag = "commitments",
    request_body = CreateCommitmentRequest,
    params(("id" = Uuid, Path, description = "Item id")),
    responses(
        (status = 201, description = "Commitment attached"),
        (status = 400, description = "Unknown commitment kind"),
    ),
    security(("serv8:catalog:sla:write" = [])))]
pub async fn create_commitment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(item_id): Path<Uuid>,
    Json(req): Json<CreateCommitmentRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:sla:write"),
    )
    .await?;

    if !matches!(req.kind.as_str(), "sla" | "ola" | "uc") {
        return Err((
            StatusCode::BAD_REQUEST,
            "kind must be sla, ola or uc".to_string(),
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

    let id = store::insert_service_level(
        &mut conn,
        env_id,
        item_id,
        &req.kind,
        &req.name,
        req.counterparty_id,
        req.calendar_id,
    )
    .await
    .map_err(err_db)?;

    let payload =
        serde_json::json!({ "item_id": item_id, "service_level_id": id, "kind": req.kind });
    sentin8::bus::outbox::insert_outbox_row(
        &mut *conn,
        env_id,
        "serv8-catalog",
        events::SLA_CHANGED,
        &payload,
    )
    .await
    .map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok((StatusCode::CREATED, Json(serde_json::json!({ "id": id }))))
}

/// One target as submitted.
#[derive(Debug, Deserialize, ToSchema)]
pub struct TargetSpec {
    /// `tto`, `ttu` or `ttr`.
    pub metric: String,
    /// `incident` or `service_request`.
    pub request_type: String,
    /// Priority 1 to 4.
    pub priority: u8,
    /// The magnitude.
    pub value: i32,
    /// `minute`, `hour`, `day` or `month`.
    pub unit: String,
}

/// The body for replacing a commitment's targets.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ReplaceTargetsRequest {
    /// The complete target set.
    pub targets: Vec<TargetSpec>,
}

/// Replace a commitment's whole target set atomically.
#[utoipa::path(put, path = "/v1/service-levels/{id}/targets", tag = "commitments",
    request_body = ReplaceTargetsRequest,
    params(("id" = Uuid, Path, description = "Commitment id")),
    responses(
        (status = 200, description = "Targets replaced"),
        (status = 400, description = "Malformed target"),
    ),
    security(("serv8:catalog:sla:write" = [])))]
pub async fn replace_targets(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(service_level_id): Path<Uuid>,
    Json(req): Json<ReplaceTargetsRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:sla:write"),
    )
    .await?;

    let mut parsed = Vec::with_capacity(req.targets.len());
    for t in &req.targets {
        let metric = parse_metric(&t.metric).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("unknown metric '{}'", t.metric),
            )
        })?;
        let request_type = parse_request_type(&t.request_type).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("unknown request type '{}'", t.request_type),
            )
        })?;
        let unit = parse_unit(&t.unit).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("unknown unit '{}'", t.unit),
            )
        })?;
        if !(1..=4).contains(&t.priority) {
            return Err((
                StatusCode::BAD_REQUEST,
                "priority must be between 1 and 4".to_string(),
            ));
        }
        if t.value <= 0 {
            return Err((
                StatusCode::BAD_REQUEST,
                "a target value must be positive".to_string(),
            ));
        }
        parsed.push(store::TargetInput {
            metric,
            request_type,
            priority: t.priority,
            value: t.value,
            unit,
        });
    }

    // A transaction is REQUIRED: `set_tenant_context` sets the RLS context with
    // `set_config(..., true)` - transaction-local - so on an autocommit pooled
    // connection the context evaporates before the first statement and every
    // write violates row-level security.
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    store::set_tenant_context(&mut conn, env_id, &a)
        .await
        .map_err(err_db)?;
    store::replace_targets(&mut conn, env_id, service_level_id, &parsed)
        .await
        .map_err(err_db)?;

    let payload = serde_json::json!({
        "service_level_id": service_level_id,
        "targets": parsed.len(),
    });
    sentin8::bus::outbox::insert_outbox_row(
        &mut *conn,
        env_id,
        "serv8-catalog",
        events::SLA_CHANGED,
        &payload,
    )
    .await
    .map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(serde_json::json!({ "targets": parsed.len() })))
}

/// Read a commitment's targets.
#[utoipa::path(get, path = "/v1/service-levels/{id}/targets", tag = "commitments",
    params(("id" = Uuid, Path, description = "Commitment id")),
    responses((status = 200, description = "The target set")),
    security(("serv8:catalog:sla:read" = [])))]
pub async fn list_targets(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(service_level_id): Path<Uuid>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:sla:read"),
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
    let rows = store::list_targets(&mut conn, env_id, service_level_id)
        .await
        .map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(
        rows.into_iter()
            .map(|t| {
                serde_json::json!({
                    "metric": t.metric,
                    "request_type": t.request_type,
                    "priority": t.priority,
                    "value": t.value,
                    "unit": t.unit,
                })
            })
            .collect(),
    ))
}

// ---------------------------------------------------------------------------
// The three evaluation endpoints
// ---------------------------------------------------------------------------

/// The commitment resolution request.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ResolveCommitmentRequest {
    /// `incident` or `service_request`.
    pub request_type: String,
    /// Priority 1 to 4.
    pub priority: u8,
    /// The catalogue item.
    pub item_id: Uuid,
    /// The channel it arrived on.
    pub channel: Option<String>,
    /// The requester's group.
    pub requester_group: Option<String>,
}

/// Resolve which commitment applies to a ticket.
///
/// The single implementation of the selection precedence, so the ticket service
/// records a decision instead of guessing.
#[utoipa::path(post, path = "/v1/resolve-commitment", tag = "evaluation",
    request_body = ResolveCommitmentRequest,
    responses((status = 200, description = "The applied commitment and the rule that matched")),
    security(("serv8:catalog:sla:read" = [])))]
pub async fn resolve_commitment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ResolveCommitmentRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:sla:read"),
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

    let rules = store::load_selection_rules(&mut conn, env_id)
        .await
        .map_err(err_db)?;
    let snapshot = TicketSnapshot {
        request_type: Some(req.request_type),
        priority: Some(req.priority),
        item_id: Some(req.item_id.to_string()),
        channel: req.channel,
        requester_group: req.requester_group,
    };
    let outcome = crate::domain::resolve_commitment(&rules, &snapshot);

    conn.commit().await.map_err(err_db)?;
    Ok(Json(serde_json::json!({
        "service_level_id": outcome.service_level_id,
        "rule_id": outcome.rule_id,
        "via_fallback": outcome.via_fallback,
    })))
}

/// The escalation plan request.
#[derive(Debug, Deserialize, ToSchema)]
pub struct EscalationPlanRequest {
    /// The commitment.
    pub service_level_id: Uuid,
}

/// Return a commitment's active escalation levels with their criteria and
/// actions, so the breach scan evaluates policy in one place.
#[utoipa::path(post, path = "/v1/escalation-plan", tag = "evaluation",
    request_body = EscalationPlanRequest,
    responses((status = 200, description = "Active levels with criteria and actions")),
    security(("serv8:catalog:sla:read" = [])))]
pub async fn escalation_plan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<EscalationPlanRequest>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:sla:read"),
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
    let levels = store::load_levels(&mut conn, env_id, req.service_level_id)
        .await
        .map_err(err_db)?;

    conn.commit().await.map_err(err_db)?;
    Ok(Json(
        levels
            .into_iter()
            .filter(|l| l.is_active)
            .map(|l| {
                serde_json::json!({
                    "id": l.id,
                    "ordinal": l.ordinal,
                    "offset_minutes": l.offset_minutes,
                    "criteria_logic": l.logic,
                    "criteria": l.criteria,
                    "actions": l.actions,
                })
            })
            .collect(),
    ))
}

/// The deadline query.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DeadlineQuery {
    /// The commitment whose targets apply.
    pub service_level_id: Uuid,
    /// When the clock started, RFC 3339.
    pub from: String,
    /// `tto`, `ttu` or `ttr`.
    pub metric: String,
    /// `incident` or `service_request`.
    pub request_type: String,
    /// Priority 1 to 4.
    pub priority: u8,
    /// Accumulated customer-pending minutes.
    #[serde(default)]
    pub pending_minutes: i64,
    /// The level ordinal to compute the firing instant for.
    pub level_ordinal: Option<i32>,
}

/// The single business-hours calculator.
///
/// Given a commitment, a start instant, a metric, a request type, a priority and
/// an accumulated pending duration, return the due instant and, when asked, the
/// firing instant of a named level. The computation order is fixed: due instant,
/// then the pending shift, then the level offset.
#[utoipa::path(get, path = "/v1/deadline", tag = "evaluation",
    params(
        ("service_level_id" = Uuid, Query, description = "Commitment"),
        ("from" = String, Query, description = "Start instant, RFC 3339"),
        ("metric" = String, Query, description = "tto, ttu or ttr"),
        ("request_type" = String, Query, description = "incident or service_request"),
        ("priority" = u8, Query, description = "Priority 1 to 4"),
        ("pending_minutes" = Option<i64>, Query, description = "Accumulated customer-pending minutes"),
        ("level_ordinal" = Option<i32>, Query, description = "Level to compute the firing instant for"),
    ),
    responses(
        (status = 200, description = "The computed deadline"),
        (status = 422, description = "No target for this metric, request type and priority"),
    ),
    security(("serv8:catalog:sla:read" = [])))]
pub async fn deadline(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DeadlineQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:sla:read"),
    )
    .await?;

    let from = chrono::DateTime::parse_from_rfc3339(&q.from)
        .map_err(|_| (StatusCode::BAD_REQUEST, "from must be RFC 3339".to_string()))?
        .with_timezone(&chrono::Utc);

    // A transaction is REQUIRED: `set_tenant_context` sets the RLS context with
    // `set_config(..., true)` - transaction-local - so on an autocommit pooled
    // connection the context evaporates before the first statement and every
    // write violates row-level security.
    let mut conn = state.pool.begin().await.map_err(err_db)?;
    store::set_tenant_context(&mut conn, env_id, &a)
        .await
        .map_err(err_db)?;

    // A missing target is a configuration error, reported as such. Defaulting to
    // zero would silently promise instant resolution.
    let Some((value, unit_raw)) = store::find_target(
        &mut conn,
        env_id,
        q.service_level_id,
        &q.metric,
        &q.request_type,
        q.priority,
    )
    .await
    .map_err(err_db)?
    else {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "no target for metric '{}', request type '{}', priority {}",
                q.metric, q.request_type, q.priority
            ),
        ));
    };

    let Some(calendar) = store::resolve_calendar(&mut conn, env_id, q.service_level_id)
        .await
        .map_err(err_db)?
    else {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the commitment resolves to no calendar; add a calendar or an environment default"
                .to_string(),
        ));
    };

    let unit = parse_unit(&unit_raw).unwrap_or(TargetUnit::Hour);
    let due_at = crate::domain::compute_due(&calendar, from, i64::from(value), unit);

    let (fires_at, level_offset) = match q.level_ordinal {
        Some(ordinal) => {
            let levels = store::load_levels(&mut conn, env_id, q.service_level_id)
                .await
                .map_err(err_db)?;
            match levels
                .into_iter()
                .find(|l| l.ordinal == ordinal && l.is_active)
            {
                Some(level) => (
                    Some(crate::domain::compute_escalation(
                        &calendar,
                        from,
                        i64::from(value),
                        unit,
                        q.pending_minutes,
                        i64::from(level.offset_minutes),
                    )),
                    Some(level.offset_minutes),
                ),
                None => (None, None),
            }
        }
        None => (None, None),
    };

    conn.commit().await.map_err(err_db)?;
    Ok(Json(serde_json::json!({
        "due_at": due_at,
        "fires_at": fires_at,
        "level_offset_minutes": level_offset,
        "crossed_holiday": crate::domain::crosses_holiday(&calendar, from, due_at),
        "calendar_id": calendar.id,
        "unit": unit_raw,
        "value": value,
    })))
}

// ---------------------------------------------------------------------------
// Escalation levels (write surface)
// ---------------------------------------------------------------------------

/// One criterion as submitted.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CriterionSpec {
    /// The field the condition reads.
    pub field: String,
    /// The comparison.
    pub operator: String,
    /// The value compared against.
    pub value: String,
}

/// One level as submitted.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LevelSpec {
    /// Gap-free order within the commitment.
    pub ordinal: i32,
    /// Minutes after the due instant.
    pub offset_minutes: i32,
    /// `and` or `or`.
    pub criteria_logic: String,
    /// When it fires. Empty means it fires on the offset alone.
    #[serde(default)]
    pub criteria: Vec<CriterionSpec>,
    /// What it does.
    #[serde(default)]
    pub actions: Vec<String>,
    /// Whether it participates.
    #[serde(default = "default_true")]
    pub is_active: bool,
}

fn default_true() -> bool {
    true
}

/// The body for replacing a commitment's escalation levels.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ReplaceLevelsRequest {
    /// The complete level set.
    pub levels: Vec<LevelSpec>,
}

/// Replace a commitment's escalation level set atomically.
#[utoipa::path(put, path = "/v1/service-levels/{id}/levels", tag = "escalation",
    request_body = ReplaceLevelsRequest,
    params(("id" = Uuid, Path, description = "Commitment id")),
    responses(
        (status = 200, description = "Levels replaced"),
        (status = 400, description = "Malformed level, criteria or action"),
    ),
    security(("serv8:catalog:sla:write" = [])))]
pub async fn replace_levels(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(service_level_id): Path<Uuid>,
    Json(req): Json<ReplaceLevelsRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:sla:write"),
    )
    .await?;

    // Validate the whole set before writing anything, so a bad level in the
    // middle does not leave a half-replaced rule set.
    let mut ordinals: Vec<i32> = req.levels.iter().map(|l| l.ordinal).collect();
    ordinals.sort_unstable();
    let expected: Vec<i32> = (1..=i32::try_from(ordinals.len()).unwrap_or(0)).collect();
    if ordinals != expected {
        return Err((
            StatusCode::BAD_REQUEST,
            "level ordinals must be gap-free and start at 1".to_string(),
        ));
    }
    for level in &req.levels {
        if level.offset_minutes < 0 {
            return Err((
                StatusCode::BAD_REQUEST,
                "a level offset cannot be negative".to_string(),
            ));
        }
        if !matches!(level.criteria_logic.as_str(), "and" | "or") {
            return Err((
                StatusCode::BAD_REQUEST,
                "criteria_logic must be 'and' or 'or'".to_string(),
            ));
        }
        for c in &level.criteria {
            if !KNOWN_OPERATORS.contains(&c.operator.as_str()) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("unknown criteria operator '{}'", c.operator),
                ));
            }
        }
        for action in &level.actions {
            if !KNOWN_ACTIONS.contains(&action.as_str()) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("unknown escalation action '{action}'"),
                ));
            }
        }
    }

    let mut tx = state.pool.begin().await.map_err(err_db)?;
    store::set_tenant_context(&mut tx, env_id, &a)
        .await
        .map_err(err_db)?;

    sqlx::query("DELETE FROM catalog.sla_levels WHERE env_id = $1 AND service_level_id = $2")
        .bind(env_id)
        .bind(service_level_id)
        .execute(&mut *tx)
        .await
        .map_err(err_db)?;

    for level in &req.levels {
        let level_id: Uuid = sqlx::query_scalar(
            r#"INSERT INTO catalog.sla_levels
                 (env_id, service_level_id, ordinal, offset_minutes, criteria_logic)
               VALUES ($1, $2, $3, $4, $5) RETURNING id"#,
        )
        .bind(env_id)
        .bind(service_level_id)
        .bind(level.ordinal)
        .bind(level.offset_minutes)
        .bind(&level.criteria_logic)
        .fetch_one(&mut *tx)
        .await
        .map_err(err_db)?;

        for c in &level.criteria {
            sqlx::query(
                r#"INSERT INTO catalog.sla_level_criteria
                     (env_id, level_id, field, operator, value) VALUES ($1, $2, $3, $4, $5)"#,
            )
            .bind(env_id)
            .bind(level_id)
            .bind(&c.field)
            .bind(&c.operator)
            .bind(&c.value)
            .execute(&mut *tx)
            .await
            .map_err(err_db)?;
        }
        for action in &level.actions {
            sqlx::query(
                "INSERT INTO catalog.sla_level_actions (env_id, level_id, action) VALUES ($1, $2, $3)",
            )
            .bind(env_id)
            .bind(level_id)
            .bind(action)
            .execute(&mut *tx)
            .await
            .map_err(err_db)?;
        }
    }

    let payload = serde_json::json!({
        "service_level_id": service_level_id,
        "levels": req.levels.len(),
    });
    sentin8::bus::outbox::insert_outbox_row(
        &mut *tx,
        env_id,
        "serv8-catalog",
        events::SLA_CHANGED,
        &payload,
    )
    .await
    .map_err(err_db)?;

    tx.commit().await.map_err(err_db)?;

    Ok(Json(serde_json::json!({ "levels": req.levels.len() })))
}

/// The declared criteria operator vocabulary.
const KNOWN_OPERATORS: &[&str] = &[
    "is",
    "is_not",
    "contains",
    "not_contains",
    "begins",
    "ends",
    "regex",
    "not_regex",
    "exists",
    "not_exists",
    "under",
    "not_under",
    "is_empty",
    "before",
    "after",
    "date_is",
    "date_is_not",
];

/// The declared escalation action vocabulary.
const KNOWN_ACTIONS: &[&str] = &[
    "assign_user",
    "assign_group",
    "assign_supplier",
    "add_observer_user",
    "add_observer_group",
    "add_requester_user",
    "add_requester_group",
    "notify",
    "remind",
    "set_sla_status",
];

// ---------------------------------------------------------------------------
// Calendars
// ---------------------------------------------------------------------------

/// A read of the commitment's resolved calendar.
#[utoipa::path(get, path = "/v1/service-levels/{id}/calendar", tag = "calendars",
    params(("id" = Uuid, Path, description = "Commitment id")),
    responses(
        (status = 200, description = "The calendar the commitment resolves to"),
        (status = 422, description = "No calendar resolves"),
    ),
    security(("serv8:catalog:sla:read" = [])))]
pub async fn commitment_calendar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(service_level_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:sla:read"),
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
    let Some(cal) = store::resolve_calendar(&mut conn, env_id, service_level_id)
        .await
        .map_err(err_db)?
    else {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "no calendar resolves for this commitment".to_string(),
        ));
    };

    conn.commit().await.map_err(err_db)?;
    Ok(Json(serde_json::json!({
        "id": cal.id,
        "name": cal.name,
        "timezone": cal.timezone,
        "is_default": cal.is_default,
        "segments": cal.segments,
        "holidays": cal.holidays,
    })))
}

fn parse_metric(raw: &str) -> Option<Metric> {
    match raw {
        "tto" => Some(Metric::Tto),
        "ttu" => Some(Metric::Ttu),
        "ttr" => Some(Metric::Ttr),
        _ => None,
    }
}

fn parse_request_type(raw: &str) -> Option<RequestType> {
    match raw {
        "incident" => Some(RequestType::Incident),
        "service_request" => Some(RequestType::ServiceRequest),
        _ => None,
    }
}

fn parse_unit(raw: &str) -> Option<TargetUnit> {
    match raw {
        "minute" => Some(TargetUnit::Minute),
        "hour" => Some(TargetUnit::Hour),
        "day" => Some(TargetUnit::Day),
        "month" => Some(TargetUnit::Month),
        _ => None,
    }
}

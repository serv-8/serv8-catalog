// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! Axum state construction and the router.
//!
//! The shell owns the pool, the TLS posture, the middleware stack, the outbox
//! relay and the audit pusher. This module adds the Shield engine and the
//! workload registry the certificate path needs.
//!
//! See `DESIGN.md` section 2.

use axum::routing::{get, post, put};

use crate::handlers::{self, AppState};

/// Build the service state inside the shell's `with_state` closure.
///
/// # Errors
///
/// A failure here is fatal on purpose: a definition service that started
/// without a Shield engine would answer every read with a verdict it could not
/// justify.
pub async fn build_state(core: sentin8::shell::ServiceCore) -> anyhow::Result<AppState> {
    let workload_registry =
        match sentin8::auth::workload_registry::WorkloadMap::boot_load("serv8:catalog").await {
            Ok(map) => map,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "serv8-catalog: workload registry unavailable at boot - certificate-workload \
                     calls fail closed until the next boot"
                );
                sentin8::auth::workload_registry::WorkloadMap::boot_load_empty("serv8:catalog")
            }
        };

    Ok(AppState {
        pool: core.pool.clone(),
        shell_config: core.config.clone(),
        workload_registry,
        policy: core.admin.policy.clone(),
        admin: core.admin.clone(),
        owner_endpoints: owner_endpoints(),
        http: reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .map_err(|e| anyhow::anyhow!("owner client: {e}"))?,
    })
}

/// Resolve the endpoints of the services the retirement guard asks about.
///
/// The catalogue asks; it never reads. Each owner's count endpoint is the
/// contract, and a service that is not deployed is absent from the map so the
/// guard can skip its check rather than fail every retirement.
fn owner_endpoints() -> std::collections::HashMap<&'static str, String> {
    let cfg = sentin8::config::Sentin8Config::from_env();
    let mut map = std::collections::HashMap::new();
    for (owner, leaf) in [
        ("serv8:ticket", "serv8-ticket"),
        ("serv8:cmdb", "serv8-cmdb"),
    ] {
        map.insert(owner, format!("https://{}", cfg.platform_domain(leaf)));
    }
    map
}

/// Add this service's routes onto the shell-provided router.
pub fn routes(router: axum::Router<AppState>) -> axum::Router<AppState> {
    use sentin8::shield::admin as adm;

    router
        .route("/v1/health", get(handlers::health))
        .route(
            "/v1/internal/status",
            get(crate::status::operational_status),
        )
        .route("/v1/admin/ui/{page}", get(crate::admin::render_page))
        .route("/v1/admin/{resource}", get(crate::admin::render_rows))
        .route(
            "/v1/items",
            get(handlers::list_items).post(handlers::create_item),
        )
        .route(
            "/v1/items/{id}/lifecycle",
            post(handlers::advance_lifecycle),
        )
        .route(
            "/v1/validate/composition",
            post(crate::validate::validate_composition),
        )
        .route(
            "/v1/definitions/export",
            get(crate::promotion::export_definitions),
        )
        .route(
            "/v1/definitions/import",
            post(crate::promotion::import_definitions),
        )
        .route("/v1/items/{id}/retire", post(crate::retire::retire_item))
        .route(
            "/v1/items/{id}/workflow",
            get(crate::catalogue::get_workflow).put(crate::catalogue::put_workflow),
        )
        .route(
            "/v1/calendars/{id}/ical-sync",
            post(crate::catalogue::ical_sync),
        )
        .route(
            "/v1/items/{id}/contracts",
            get(handlers::list_contracts).post(handlers::create_commitment),
        )
        .route(
            "/v1/service-levels/{id}/targets",
            get(handlers::list_targets).put(handlers::replace_targets),
        )
        .route(
            "/v1/service-levels/{id}/levels",
            put(handlers::replace_levels),
        )
        .route(
            "/v1/service-levels/{id}/calendar",
            get(handlers::commitment_calendar),
        )
        .route("/v1/resolve-commitment", post(handlers::resolve_commitment))
        .route("/v1/escalation-plan", post(handlers::escalation_plan))
        .route("/v1/deadline", get(handlers::deadline))
        // Sentin8:Policy admin API (shared implementation).
        .route(
            "/v1/admin/policy-sets",
            get(adm::list_policy_sets::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/{name}",
            get(adm::get_policy_set::<AppState>)
                .put(adm::put_policy_set::<AppState>)
                .delete(adm::delete_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/{name}/test",
            post(adm::test_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/enforce",
            post(adm::admin_enforce_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/shadow",
            post(adm::admin_shadow_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/policy-sets/disable",
            post(adm::admin_disable_policy_set::<AppState>),
        )
        .route(
            "/v1/admin/relations",
            get(adm::list_relations::<AppState>)
                .put(adm::put_relation::<AppState>)
                .delete(adm::delete_relation::<AppState>),
        )
        .route(
            "/v1/admin/relations/check",
            get(adm::check_relation::<AppState>),
        )
        .route(
            "/v1/admin/attributes",
            get(adm::list_attributes::<AppState>)
                .put(adm::put_attribute::<AppState>)
                .delete(adm::delete_attribute::<AppState>),
        )
}

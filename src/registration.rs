// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! Service self-registration data for Serv8:Catalog.
//!
//! Output via `--print-registration`. `sentin8-cli vertical enroll` provisions
//! the platform and vertical rows from it.
//!
//! See `registry.md` and `DESIGN.md` section 4.

use sentin8::registration::{
    AdminScope, M2mGrant, PgRole, PolicySetDecl, Registration, SqlMigration,
};

const SQL_1_INIT: &str = include_str!("../sql/init.sql");

const PG_ROLES: &[PgRole] = &[PgRole {
    scope: "serv8:catalog:read,serv8:catalog:write",
    role: "serv8_catalog_service",
    bypass_rls: false,
    database: "serv8",
    cross_schema_grants: &[],
}];

/// The pages Sentin8:Dash renders for this service.
///
/// Declared rather than discovered: Dash builds its sidebar from this list, so a
/// page that is not here is unreachable no matter what the renderer knows about.
/// The Material Icons code points are the same ones the catalogue's own routes
/// use, so the sidebar and the page header agree.
const ADMIN_PAGES: &[sentin8::registration::AdminUiPage] = &[
    sentin8::registration::AdminUiPage {
        route: "items",
        label: "Catalogue items",
        ui_endpoint: "/v1/admin/ui/items",
        data_endpoint: "/v1/items",
        icon: "0xe8b8",
    },
    sentin8::registration::AdminUiPage {
        route: "commitments",
        label: "Commitments",
        ui_endpoint: "/v1/admin/ui/commitments",
        data_endpoint: "/v1/items",
        icon: "0xe7f1",
    },
    sentin8::registration::AdminUiPage {
        route: "calendars",
        label: "Calendars",
        ui_endpoint: "/v1/admin/ui/calendars",
        data_endpoint: "/v1/service-levels",
        icon: "0xe935",
    },
];

const ADMIN_SCOPES: &[AdminScope] = &[
    AdminScope::Tuple("serv8:catalog:admin", "serv8:catalog:item:read"),
    AdminScope::Tuple("serv8:catalog:admin", "serv8:catalog:item:write"),
    AdminScope::Tuple("serv8:catalog:admin", "serv8:catalog:item:retire"),
    AdminScope::Tuple("serv8:catalog:admin", "serv8:catalog:sla:read"),
    AdminScope::Tuple("serv8:catalog:admin", "serv8:catalog:sla:write"),
    AdminScope::Tuple("serv8:catalog:admin", "serv8:catalog:calendar:write"),
];

const M2M_GRANTS: &[M2mGrant] = &[
    M2mGrant {
        workload: "serv8:catalog",
        scopes: &["sentin8:bus:produce", "sentin8:bus:consume"],
    },
    M2mGrant {
        workload: "catalog",
        scopes: &["sentin8:bus:produce", "sentin8:bus:consume"],
    },
    M2mGrant {
        workload: "serv8:catalog-policy",
        scopes: &["sentin8:bus:consume", "sentin8:stat:measure"],
    },
    M2mGrant {
        workload: "catalog-policy",
        scopes: &["sentin8:bus:consume", "sentin8:stat:measure"],
    },
    M2mGrant {
        workload: "catalog-audit",
        scopes: &["sentin8:sys:audit:write"],
    },
    // The database-free HostContextResolver's resolve workload: on a
    // cache miss it calls Sys `GET /v1/resolve/hostname` with this
    // certificate identity (sentin8-tls context.rs `resolve_transport`).
    // Without it the resolve 401s and every tenant hostname answers 421
    // (Misdirected Request) - the app shows "Could not load".
    M2mGrant {
        workload: "serv8-catalog-tls",
        scopes: &["sentin8:sys:instances:read"],
    },

];

const POLICIES: &[PolicySetDecl] = &[PolicySetDecl {
    policy_set_name: "serv8-catalog-authorization",
    description: "The catalogue, its commitments, targets, rules and calendars are human-written; every consumer reads.",
    policies: r#"
permit(
    principal,
    action in [
        Action::"serv8:catalog:item:read",
        Action::"serv8:catalog:sla:read"
    ],
    resource
) when {
    principal.env_id != ""
};

// Writes: the action's OWN scope is what an app requests at sign-in
// (`serv8:catalog:item:write` in the Admin app's OAuth defaults), so gating on
// the vertical admin scope alone refused every real app write. Each action
// therefore accepts its own scope, and the vertical admin scope stays as the
// operator/CLI path (the bank8 house pattern).
permit(
    principal,
    action == Action::"serv8:catalog:item:write",
    resource
) when {
    principal.scopes.contains("serv8:catalog:item:write")
    || principal.scopes.contains("serv8:catalog:admin")
};

permit(
    principal,
    action == Action::"serv8:catalog:item:retire",
    resource
) when {
    principal.scopes.contains("serv8:catalog:item:retire")
    || principal.scopes.contains("serv8:catalog:admin")
};

permit(
    principal,
    action == Action::"serv8:catalog:sla:write",
    resource
) when {
    principal.scopes.contains("serv8:catalog:sla:write")
    || principal.scopes.contains("serv8:catalog:admin")
};

permit(
    principal,
    action == Action::"serv8:catalog:calendar:write",
    resource
) when {
    principal.scopes.contains("serv8:catalog:calendar:write")
    || principal.scopes.contains("serv8:catalog:admin")
};
"#,
    schema: Some(
        r#"entity User { scopes: Set<String>, env_id: String };
entity Resource;
action "serv8:catalog:calendar:write" appliesTo { principal: [User], resource: [Resource] };
action "serv8:catalog:item:read" appliesTo { principal: [User], resource: [Resource] };
action "serv8:catalog:item:retire" appliesTo { principal: [User], resource: [Resource] };
action "serv8:catalog:item:write" appliesTo { principal: [User], resource: [Resource] };
action "serv8:catalog:sla:read" appliesTo { principal: [User], resource: [Resource] };
action "serv8:catalog:sla:write" appliesTo { principal: [User], resource: [Resource] };"#,
    ),
    mode: "enforced",
    default_enabled: true,
}];

/// Print the registration JSON for the CLI.
///
/// # Errors
///
/// Propagates a serialization failure rather than emitting a partial document.
pub fn print(section: Option<String>) -> anyhow::Result<()> {
    let reg = Registration {
        service_type: "serv8:catalog",
        subdomain: "catalog",
        health_path: "/v1/health",
        exposure: "internal",
        admin_scopes: ADMIN_SCOPES,
        error_codes: &[],
        consent_providers: &[],
        consent_flows: &[],
        admin_ui: Some(sentin8::registration::AdminUi {
            label: "Serv8 Catalogue",
            icon: "0xe8b8",
            service_flag: "serv8_catalog",
            pages: ADMIN_PAGES,
        }),
        sql_migrations: vec![SqlMigration {
            version: 1,
            name: "init",
            sql: SQL_1_INIT,
        }],
        pg_roles: PG_ROLES,
        policies: POLICIES,
        relations: &[],
        event_triggers: &[],
        schedules: &[],
        audit_findings: None,
        service_actions: None,
        m2m_grants: Some(M2M_GRANTS),
        openapi_url: "/openapi.json",
        openapi: crate::openapi::dump,
    };
    sentin8::registration::print_registration(section, &reg, crate::openapi::dump)
}

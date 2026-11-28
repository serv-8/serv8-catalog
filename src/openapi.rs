// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! OpenAPI document for Serv8:Catalog.

use utoipa::OpenApi;

/// The assembled OpenAPI document.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Serv8:Catalog",
        description = "The definition plane: the service catalogue, the \
                       commitments that attach to it, the targets that carry the \
                       time values, the escalation rules, and the shared \
                       calendars every deadline is computed through.",
        license(name = "Apache-2.0")
    ),
    paths(
        crate::handlers::health,
        crate::status::operational_status,
        crate::admin::render_page,
        crate::handlers::list_items,
        crate::handlers::create_item,
        crate::handlers::advance_lifecycle,
        crate::handlers::list_contracts,
        crate::handlers::create_commitment,
        crate::handlers::list_targets,
        crate::handlers::replace_targets,
        crate::handlers::replace_levels,
        crate::handlers::commitment_calendar,
        crate::handlers::resolve_commitment,
        crate::handlers::escalation_plan,
        crate::handlers::deadline,
        crate::retire::retire_item,
        crate::validate::validate_composition,
        crate::promotion::export_definitions,
        crate::promotion::import_definitions,
        crate::catalogue::ical_sync,
        crate::catalogue::put_workflow,
        crate::catalogue::get_workflow
    ),
    components(schemas(
        crate::status::OperationalStatus,
        crate::handlers::ItemView,
        crate::handlers::CreateItemRequest,
        crate::handlers::CreateCommitmentRequest,
        crate::handlers::TargetSpec,
        crate::handlers::ReplaceTargetsRequest,
        crate::handlers::CriterionSpec,
        crate::handlers::LevelSpec,
        crate::handlers::ReplaceLevelsRequest,
        crate::handlers::ResolveCommitmentRequest,
        crate::handlers::EscalationPlanRequest,
        crate::handlers::DeadlineQuery,
        crate::validate::CompositionBody,
        crate::validate::SegmentSpec,
        crate::validate::OrdinalSpec,
        crate::validate::CompositionProjection,
        crate::validate::CompositionProblem,
        crate::promotion::DefinitionSet,
        crate::promotion::ItemDoc,
        crate::promotion::CalendarDoc,
        crate::promotion::SegmentDoc,
        crate::promotion::HolidayDoc,
        crate::promotion::CommitmentDoc,
        crate::promotion::TargetDoc,
        crate::promotion::ImportResult,
        crate::promotion::Provenance,
        crate::retire::RetirementBlocker,
        crate::retire::RetirementRefused,
        crate::catalogue::IcalSyncResult,
        crate::catalogue::WorkflowRequest,
        crate::catalogue::WorkflowView,
    )),
    tags(
        (name = "health", description = "Liveness"),
        (name = "status", description = "Operational lags"),
        (name = "definitions", description = "Export and import a definition set"),
        (name = "items", description = "Catalogue items and their lifecycle"),
        (name = "commitments", description = "Commitments and their targets"),
        (name = "escalation", description = "Escalation rule sets"),
        (name = "calendars", description = "Working-time calendars"),
        (name = "evaluation", description = "Commitment resolution, escalation plan and the deadline helper"),
    )
)]
pub struct CatalogOpenApi;

/// Serialize the OpenAPI document for the registration dump.
///
/// Returns `Value::Null` rather than panicking: this runs inside the CLI's
/// `--print-registration` path, where a panic would surface as an opaque process
/// crash instead of a diagnosable error.
pub fn dump() -> serde_json::Value {
    use utoipa::OpenApi as _;
    serde_json::to_value(CatalogOpenApi::openapi()).unwrap_or(serde_json::Value::Null)
}

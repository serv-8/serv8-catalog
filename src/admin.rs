// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! The admin UI: remote-widget page definitions.
//!
//! This service declares its pages once in `registration.rs` and renders them
//! here. Sentin8:Dash reads the declaration to build its sidebar and fetches a
//! page definition when a route is opened. See `DESIGN.md` section 4.
//!
//! # Every page renders something
//!
//! A page that cannot load its data still returns a definition: an empty state
//! with a sentence explaining what would be here. An admin screen that returns a
//! blank panel, or worse an error, when a tenant has not configured something is a
//! screen that looks broken. The empty state is the most-read state in any admin
//! console, because it is the one every environment starts in.
//!
//! # The definition is data, not markup
//!
//! A page is a widget tree that Dash renders natively. Nothing here emits HTML:
//! the same tree can be rendered by a different host, and a page definition is
//! safe to log and diff, which is what makes an admin console testable.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use sentin8::sdui::{
    AdminPage, AdminUiAction, AdminUiActionType, AdminUiPage, AdminUiResponse, SduiWidget,
    WidgetCard, WidgetContainer, WidgetText, WidgetTextType,
};

use crate::handlers::AppState;

/// The pages this service offers, in sidebar order.
///
/// The route names match the declaration in `registration.rs`; a route here that
/// the declaration does not name is unreachable, because Dash builds its sidebar
/// from the declaration and nothing else.
pub const PAGES: &[(&str, &str)] = &[
    ("items", "Catalogue items"),
    ("commitments", "Commitments"),
    ("calendars", "Calendars"),
];

/// Render one page definition.
///
/// An unknown route is a 404 rather than a blank page, because Dash builds its
/// sidebar from the same list and a route that is not in it is a bug rather than a
/// user gesture.
#[utoipa::path(get, path = "/v1/admin/ui/{page}", tag = "admin",
    params(("page" = String, Path, description = "Page route")),
    responses(
        (status = 200, description = "The page definition"),
        (status = 404, description = "No such page"),
    ),
    security(("serv8:catalog:admin" = [])))]
pub async fn render_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(page): Path<String>,
) -> Result<Json<AdminUiResponse>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let _env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:admin"),
    )
    .await?;

    let Some((_, label)) = PAGES.iter().find(|(route, _)| *route == page) else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("no admin page named '{page}'"),
        ));
    };

    Ok(Json(AdminUiResponse::Page {
        page: page_for(&page, label),
    }))
}

/// Build the page definition for one route.
///
/// The empty state names the data endpoint the page reads, so an operator looking
/// at an empty screen knows what to populate rather than only that it is empty.
fn page_for(route: &str, label: &str) -> AdminUiPage {
    let body = match route {
        "items" => empty_state(
            "No catalogue items yet",
            "A catalogue item is the thing this environment promises. Add one to \
             start attaching commitments and targets to it.",
            "/v1/items",
        ),
        "commitments" => empty_state(
            "No commitments yet",
            "A commitment is the promise attached to a catalogue item: an SLA with a \
             customer, an OLA with a team, or an underpinning contract with a supplier.",
            "/v1/items",
        ),
        "calendars" => empty_state(
            "No calendars yet",
            "A calendar is the working time every deadline is computed through. One \
             default calendar is created when the environment is bootstrapped.",
            "/v1/service-levels",
        ),
        _ => empty_state(
            "Nothing here yet",
            "This page has no content in this environment.",
            "/v1/health",
        ),
    };

    AdminPage::new(label)
        .widget(SduiWidget::Container(WidgetContainer {
            direction: Default::default(),
            spacing: 16.0,
            padding: 0.0,
            children: vec![body],
        }))
        .action(AdminUiAction {
            label: "Policy".to_string(),
            action_type: AdminUiActionType::Link,
            route: Some("policy-sets".to_string()),
            endpoint: None,
            icon: Some("0xe8b8".to_string()),
        })
        .build()
}

/// An empty state, as the one widget every page starts with.
fn empty_state(title: &str, explanation: &str, data_endpoint: &str) -> SduiWidget {
    SduiWidget::Card(WidgetCard {
        title: Some(title.to_string()),
        subtitle: None,
        children: vec![
            SduiWidget::Text(WidgetText {
                text: explanation.to_string(),
                text_type: WidgetTextType::Body,
                align: Default::default(),
                max_lines: None,
            }),
            SduiWidget::Text(WidgetText {
                text: format!("This page reads {data_endpoint}."),
                text_type: WidgetTextType::Caption,
                align: Default::default(),
                max_lines: None,
            }),
        ],
        actions: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_declared_page_renders_a_definition() {
        // A route the sidebar offers but the renderer refuses is an admin console
        // with a dead entry in it.
        for (route, label) in PAGES {
            let page = page_for(route, label);
            assert_eq!(page.title, *label);
            assert!(
                !page.widgets.is_empty(),
                "route {route} must render something"
            );
        }
    }

    #[test]
    fn an_empty_page_explains_what_would_be_here() {
        // The empty state is the most-read state in any admin console, because it
        // is the one every environment starts in.
        let page = page_for("items", "Catalogue items");
        let rendered = serde_json::to_string(&page).expect("a page serializes");
        assert!(rendered.contains("No catalogue items yet"));
        // And it names the endpoint, so an operator knows what to populate.
        assert!(rendered.contains("/v1/items"));
    }

    #[test]
    fn the_policy_action_is_offered_from_every_page() {
        // Policy administration is reachable without knowing a URL, which is the
        // difference between a feature and a rumour.
        for (route, label) in PAGES {
            let page = page_for(route, label);
            assert_eq!(page.actions.len(), 1);
            assert_eq!(page.actions[0].route.as_deref(), Some("policy-sets"));
        }
    }

    #[test]
    fn the_declared_routes_are_unique() {
        // Two pages on one route means the second is unreachable and the first is
        // whichever Dash happened to render.
        let mut seen = std::collections::HashSet::new();
        for (route, _) in PAGES {
            assert!(seen.insert(*route), "route {route} is declared twice");
        }
    }
}

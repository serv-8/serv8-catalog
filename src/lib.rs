// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! Sentin8 Serv8:Catalog - the definition plane.
//!
//! The vertical's authoritative answer to three questions: what services exist,
//! what each one promises, and what a deadline actually is. Every other service
//! reads this service's public API; no other service reads the `catalog`
//! schema.
//!
//! See `DESIGN.md` section 1 for what this service owns and section 3 for the
//! data model.

#![deny(missing_docs)]

/// The admin UI page definitions.
pub mod admin;
/// Request authentication - certificate first, bearer fallback.
pub mod auth;
/// Holiday feed import and the request contract.
pub mod catalogue;
/// Pure domain logic: working-time arithmetic, commitment selection, escalation.
pub mod domain;
/// HTTP handlers.
pub mod handlers;
/// OpenAPI spec assembly.
pub mod openapi;
/// The Shield authorization bridge.
pub mod policy;
/// Service self-registration declarations.
/// Configuration promotion between environments.
pub mod promotion;
pub mod registration;
/// Retirement guard.
pub mod retire;
/// Axum router and state construction.
pub mod server;
/// Storage: the SQL behind each handler.
/// Operational visibility.
pub mod status;
/// Storage: the SQL behind each handler.
pub mod store;
/// Form-time validation for composition.
pub mod validate;

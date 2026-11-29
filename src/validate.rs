// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! Form-time validation for contract and rule composition.
//!
//! The same rules the write path enforces, exposed as a projection so a composer
//! can see what is wrong before submitting rather than after. See `DESIGN.md`
//! section 4 (the form-time plane) and section 8.
//!
//! # The rules are checked twice, and that is the point
//!
//! The projection is for the person composing. The submission path does not trust
//! it: a caller that never asked has skipped the check, not the rule. So the same
//! functions run in both places, and the projection is a preview of an answer that
//! will be recomputed.
//!
//! # Three composition errors, and they are all the same error
//!
//! An overlapping calendar segment, a gap in the level ordinals, and an ordinal
//! that starts at the wrong number are all ways of describing a timeline that has
//! no answer for some instant. The projection names which one it found, because an
//! operator fixing it needs to know where to look, but the refusal is one refusal:
//! the composition does not describe a timeline.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::handlers::AppState;

/// One problem a composition has.
#[derive(Debug, Serialize, ToSchema)]
pub struct CompositionProblem {
    /// The field at fault.
    pub field: String,
    /// What is wrong.
    pub problem: String,
}

/// One calendar segment as a composer supplies it.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct SegmentSpec {
    /// The weekday, `0` for Sunday.
    pub day_of_week: i16,
    /// Opens at, as `HH:MM:SS`.
    pub begins_at: String,
    /// Closes at.
    pub ends_at: String,
}

/// One escalation level as a composer supplies it.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct OrdinalSpec {
    /// The gap-free order within the commitment, starting at 1.
    pub ordinal: i32,
    /// Minutes after the due instant.
    pub offset_minutes: i32,
}

/// The body for a composition check.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CompositionBody {
    /// The calendar segments, when the composition includes a calendar.
    #[serde(default)]
    pub segments: Vec<SegmentSpec>,
    /// The escalation levels, when the composition includes a ladder.
    #[serde(default)]
    pub levels: Vec<OrdinalSpec>,
}

/// The projection a composer reads.
#[derive(Debug, Serialize, ToSchema)]
pub struct CompositionProjection {
    /// The problems found. Empty when the composition is valid.
    pub problems: Vec<CompositionProblem>,
    /// Whether the composition may be submitted.
    pub acceptable: bool,
    /// The fields the composer may still change.
    ///
    /// Reported so a renderer can lock the rest: a field that will be refused is
    /// better disabled than rejected.
    pub editable: Vec<String>,
    /// The fields that are fixed once the composition is valid.
    pub locked: Vec<String>,
}

/// Check a composition before it is submitted.
#[utoipa::path(post, path = "/v1/validate/composition", tag = "validation",
    request_body = CompositionBody,
    responses((status = 200, description = "The projection", body = CompositionProjection)),
    security(("serv8:catalog:item:read" = [])))]
pub async fn validate_composition(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CompositionBody>,
) -> Result<Json<CompositionProjection>, (StatusCode, String)> {
    let a =
        crate::auth::verify_cert_or_token(&state.workload_registry, &state.shell_config, &headers)
            .await?;
    let _env_id = crate::auth::require_request_env(&headers, &a)?;
    crate::policy::require(
        &state.policy,
        &a,
        &headers,
        sentin8::shield::EvalTarget::new("serv8:catalog:item:read"),
    )
    .await?;

    let mut problems = Vec::new();
    problems.extend(segment_problems(&body.segments));
    problems.extend(ordinal_problems(&body.levels));

    let acceptable = problems.is_empty();
    Ok(Json(CompositionProjection {
        problems,
        acceptable,
        editable: if acceptable {
            vec![]
        } else {
            vec!["segments".into(), "levels".into()]
        },
        locked: if acceptable {
            vec!["segments".into(), "levels".into()]
        } else {
            vec![]
        },
    }))
}

/// Check that no two segments on one weekday overlap.
///
/// The check mirrors the storage trigger exactly, so the projection and the
/// submission cannot disagree about whether a composition is valid. A preview that
/// says yes and a commit that says no is worse than no preview at all.
pub fn segment_problems(segments: &[SegmentSpec]) -> Vec<CompositionProblem> {
    let mut problems = Vec::new();
    let mut by_day: std::collections::BTreeMap<i16, Vec<(i32, i32, usize)>> =
        std::collections::BTreeMap::new();

    for (index, segment) in segments.iter().enumerate() {
        if !(0..=6).contains(&segment.day_of_week) {
            problems.push(CompositionProblem {
                field: format!("segments[{index}].day_of_week"),
                problem: "a weekday is 0 to 6".into(),
            });
            continue;
        }
        let Some(begins) = parse_time(&segment.begins_at) else {
            problems.push(CompositionProblem {
                field: format!("segments[{index}].begins_at"),
                problem: "expected HH:MM or HH:MM:SS".into(),
            });
            continue;
        };
        let Some(ends) = parse_time(&segment.ends_at) else {
            problems.push(CompositionProblem {
                field: format!("segments[{index}].ends_at"),
                problem: "expected HH:MM or HH:MM:SS".into(),
            });
            continue;
        };
        if begins >= ends {
            problems.push(CompositionProblem {
                field: format!("segments[{index}]"),
                problem: "a segment closes after it opens".into(),
            });
            continue;
        }
        by_day
            .entry(segment.day_of_week)
            .or_default()
            .push((begins, ends, index));
    }

    for (day, mut spans) in by_day {
        spans.sort_by_key(|(begins, _, _)| *begins);
        for pair in spans.windows(2) {
            let (_, first_ends, first_index) = pair[0];
            let (second_begins, _, second_index) = pair[1];
            if second_begins < first_ends {
                problems.push(CompositionProblem {
                    field: format!("segments[{first_index}]"),
                    problem: format!(
                        "overlaps segments[{second_index}] on weekday {day}: the working time \
                         has two answers for the same instant"
                    ),
                });
            }
        }
    }

    problems
}

/// Check that the ordinals are gap-free and start at one.
pub fn ordinal_problems(levels: &[OrdinalSpec]) -> Vec<CompositionProblem> {
    let mut problems = Vec::new();
    if levels.is_empty() {
        return problems;
    }

    let mut ordinals: Vec<i32> = levels.iter().map(|l| l.ordinal).collect();
    ordinals.sort_unstable();

    if ordinals[0] != 1 {
        problems.push(CompositionProblem {
            field: "levels[0].ordinal".into(),
            problem: format!("the ladder starts at 1, not {}", ordinals[0]),
        });
    }

    for pair in ordinals.windows(2) {
        if pair[1] == pair[0] {
            problems.push(CompositionProblem {
                field: "levels".into(),
                problem: format!("ordinal {} appears twice", pair[0]),
            });
        } else if pair[1] != pair[0] + 1 {
            problems.push(CompositionProblem {
                field: "levels".into(),
                problem: format!("a level is missing between {} and {}", pair[0], pair[1]),
            });
        }
    }

    problems
}

/// Parse a time to seconds since midnight.
fn parse_time(raw: &str) -> Option<i32> {
    let mut parts = raw.trim().split(':');
    let hours: i32 = parts.next()?.parse().ok()?;
    let minutes: i32 = parts.next()?.parse().ok()?;
    let seconds: i32 = parts.next().unwrap_or("0").parse().ok()?;
    if !(0..24).contains(&hours) || !(0..60).contains(&minutes) || !(0..60).contains(&seconds) {
        return None;
    }
    Some(hours * 3600 + minutes * 60 + seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(day: i16, begins: &str, ends: &str) -> SegmentSpec {
        SegmentSpec {
            day_of_week: day,
            begins_at: begins.into(),
            ends_at: ends.into(),
        }
    }

    #[test]
    fn adjacent_segments_do_not_overlap() {
        // Nine to twelve and twelve to five is a full day, not a conflict. The
        // boundary belongs to neither segment exclusively.
        assert!(
            segment_problems(&[span(1, "09:00", "12:00"), span(1, "12:00", "17:00"),]).is_empty()
        );
    }

    #[test]
    fn overlapping_segments_are_refused() {
        // Two answers for the same instant is a calendar nobody can compute
        // through.
        let problems = segment_problems(&[span(1, "09:00", "13:00"), span(1, "12:00", "17:00")]);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].problem.contains("overlaps"));
    }

    #[test]
    fn segments_on_different_days_never_conflict() {
        // The same hours on Monday and Tuesday are the working week, not an
        // overlap.
        assert!(
            segment_problems(&[span(1, "09:00", "17:00"), span(2, "09:00", "17:00"),]).is_empty()
        );
    }

    #[test]
    fn a_segment_that_closes_before_it_opens_is_refused() {
        let problems = segment_problems(&[span(1, "17:00", "09:00")]);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].problem.contains("closes after it opens"));
    }

    #[test]
    fn a_weekday_outside_the_range_is_refused() {
        assert_eq!(segment_problems(&[span(7, "09:00", "17:00")]).len(), 1);
        assert_eq!(segment_problems(&[span(-1, "09:00", "17:00")]).len(), 1);
    }

    #[test]
    fn a_malformed_time_is_refused_rather_than_skipped() {
        // A segment nobody can parse is a segment the calendar cannot honour, and
        // skipping it would silently shorten the working week.
        assert_eq!(segment_problems(&[span(1, "nine", "17:00")]).len(), 1);
        assert_eq!(segment_problems(&[span(1, "09:00", "25:00")]).len(), 1);
    }

    #[test]
    fn a_gap_free_ladder_is_accepted() {
        let levels = vec![
            OrdinalSpec {
                ordinal: 1,
                offset_minutes: 0,
            },
            OrdinalSpec {
                ordinal: 2,
                offset_minutes: 15,
            },
            OrdinalSpec {
                ordinal: 3,
                offset_minutes: 60,
            },
        ];
        assert!(ordinal_problems(&levels).is_empty());
    }

    #[test]
    fn a_missing_ordinal_is_refused() {
        // A gap means a level that never fires, and an operator who configured
        // three levels and got two escalations will not notice for months.
        let levels = vec![
            OrdinalSpec {
                ordinal: 1,
                offset_minutes: 0,
            },
            OrdinalSpec {
                ordinal: 3,
                offset_minutes: 60,
            },
        ];
        let problems = ordinal_problems(&levels);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].problem.contains("missing"));
    }

    #[test]
    fn an_ordinal_starting_above_one_is_refused() {
        let levels = vec![OrdinalSpec {
            ordinal: 2,
            offset_minutes: 0,
        }];
        assert_eq!(ordinal_problems(&levels).len(), 1);
    }

    #[test]
    fn a_duplicate_ordinal_is_refused() {
        let levels = vec![
            OrdinalSpec {
                ordinal: 1,
                offset_minutes: 0,
            },
            OrdinalSpec {
                ordinal: 1,
                offset_minutes: 30,
            },
        ];
        assert!(ordinal_problems(&levels)
            .iter()
            .any(|p| p.problem.contains("twice")));
    }

    #[test]
    fn an_empty_composition_is_acceptable() {
        // A commitment with no ladder and no calendar of its own is legitimate:
        // it inherits the environment's default.
        assert!(segment_problems(&[]).is_empty());
        assert!(ordinal_problems(&[]).is_empty());
    }
}

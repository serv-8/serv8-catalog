// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Serv8:Catalog
// SPDX-License-Identifier: Apache-2.0

//! Pure domain logic: working-time arithmetic, commitment selection, and
//! escalation scheduling.
//!
//! This module is where the vertical's deadline correctness lives, so it is
//! dependency-free and proved by unit tests rather than by an integration run.
//!
//! Three rules are load-bearing and are each expressed as a function:
//!
//! 1. A `day` or `month` target resolves through **whole working days**, not
//!    through a minute count. A three-business-day promise is not 72 hours.
//! 2. The escalation instant is computed in a fixed order: the due instant
//!    first, then the pending shift, then the level offset. Applying the offset
//!    before the shift would place an escalation before the due date whenever
//!    the customer had been holding the ticket.
//! 3. Criteria combine by the declared logic, and a level with no criteria
//!    fires purely on its offset.
//!
//! See `DESIGN.md` section 3 ("Precedence for deadline resolution", "Which
//! commitment applies to a ticket", "Escalation levels are rules with
//! actions", "Unit modes").

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use serv8::catalog::contracts::{
    Calendar, CalendarSegment, CriteriaLogic, Criterion, Metric, TargetUnit,
};

/// One day's working windows, resolved to concrete instants for one calendar day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayWindow {
    /// The day the windows fall on.
    pub date: NaiveDate,
    /// The working windows, in local wall-clock time.
    pub windows: Vec<(NaiveTime, NaiveTime)>,
}

/// Whether a date falls on a holiday in the set.
pub fn is_holiday(date: NaiveDate, holidays: &[serv8::catalog::contracts::Holiday]) -> bool {
    holidays.iter().any(|h| {
        if h.is_perpetual {
            // A perpetual holiday recurs annually on its month and day.
            h.begins_on.month() == date.month() && h.begins_on.day() == date.day()
        } else {
            h.begins_on == date
        }
    })
}

/// The working windows for a date, given a calendar and its holiday set.
///
/// A weekend with no segments, or a holiday, yields no windows. That is what
/// makes the arithmetic skip non-working time rather than count it.
pub fn windows_for(date: NaiveDate, calendar: &Calendar) -> DayWindow {
    if is_holiday(date, &calendar.holidays) {
        return DayWindow {
            date,
            windows: Vec::new(),
        };
    }
    let dow = weekday_index(date);
    let mut windows: Vec<(NaiveTime, NaiveTime)> = calendar
        .segments
        .iter()
        .filter(|s| s.day_of_week == dow)
        .filter_map(segment_times)
        .collect();
    windows.sort();
    DayWindow { date, windows }
}

fn weekday_index(date: NaiveDate) -> u8 {
    match date.weekday() {
        Weekday::Sun => 0,
        Weekday::Mon => 1,
        Weekday::Tue => 2,
        Weekday::Wed => 3,
        Weekday::Thu => 4,
        Weekday::Fri => 5,
        Weekday::Sat => 6,
    }
}

fn segment_times(s: &CalendarSegment) -> Option<(NaiveTime, NaiveTime)> {
    let begin = NaiveTime::from_num_seconds_from_midnight_opt(s.begins_at_secs, 0)?;
    let end = NaiveTime::from_num_seconds_from_midnight_opt(s.ends_at_secs, 0)?;
    if begin >= end {
        return None;
    }
    Some((begin, end))
}

/// The end of the Nth whole working day at or after `from`.
///
/// A `day` or `month` target lands at the **end of the working day**, not at
/// N x 24 hours, because a calendar-relative promise and an elapsed-time promise
/// are different promises.
///
/// A calendar with no working windows at all falls back to calendar days, so a
/// misconfigured calendar produces a deadline rather than an infinite loop; the
/// result still crosses no holiday because there is nothing to cross.
pub fn add_working_days(calendar: &Calendar, from: DateTime<Utc>, days: i64) -> DateTime<Utc> {
    if days <= 0 {
        return from;
    }

    // The convention is the business one: a promise of three working days made
    // on a Monday lands at the end of Wednesday, because Monday is the first
    // working day. A start outside working time begins counting on the next
    // working day instead, so a Friday-evening request of one working day lands
    // on Monday.
    let start_date = from.date_naive();
    let start_day = windows_for(start_date, calendar);
    let starts_inside_working_time = start_day
        .windows
        .iter()
        .any(|(b, e)| to_utc(start_date, *b) <= from && from < to_utc(start_date, *e));

    let mut remaining = if starts_inside_working_time {
        days - 1
    } else {
        days
    };
    let mut cursor = start_date;

    // Bounded so a calendar with no segments cannot spin: 3660 days is a
    // decade, far past any real service target.
    let mut guard = 0;
    while remaining > 0 && guard < 3_660 {
        cursor += Duration::days(1);
        if !windows_for(cursor, calendar).windows.is_empty() {
            remaining -= 1;
        }
        guard += 1;
    }

    // Land at the end of that day's last working window.
    let window = windows_for(cursor, calendar);
    match window.windows.last() {
        Some((_, end)) => to_utc(cursor, *end),
        None => to_utc(
            cursor,
            NaiveTime::from_hms_opt(23, 59, 59).unwrap_or_default(),
        ),
    }
}

fn add_working_minutes(calendar: &Calendar, from: DateTime<Utc>, minutes: i64) -> DateTime<Utc> {
    if minutes <= 0 {
        return from;
    }
    let mut remaining = minutes;
    let mut cursor = from.date_naive();
    let mut guard = 0;

    while remaining > 0 && guard < 3_660 {
        let day = windows_for(cursor, calendar);
        for (begin, end) in &day.windows {
            let seg_start = to_utc(cursor, *begin);
            let seg_end = to_utc(cursor, *end);
            // Start counting at whichever is later: the window's start or the
            // instant we are actually at.
            let start = if seg_start > from { seg_start } else { from };
            if start >= seg_end {
                continue;
            }
            let available = (seg_end - start).num_minutes();
            if available >= remaining {
                return start + Duration::minutes(remaining);
            }
            remaining -= available;
        }
        cursor += Duration::days(1);
        guard += 1;
    }
    // Never reached for a well-formed calendar with any working time.
    from + Duration::minutes(minutes)
}

fn to_utc(date: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    Utc.from_utc_datetime(&date.and_time(time))
}

/// Compute a due instant through the calendar, honouring the unit mode.
///
/// `unit` selects the arithmetic: `minute` and `hour` are elapsed working
/// minutes, `day` and `month` are whole working days landing at the end of the
/// day. The value is interpreted accordingly.
pub fn compute_due(
    calendar: &Calendar,
    from: DateTime<Utc>,
    value: i64,
    unit: TargetUnit,
) -> DateTime<Utc> {
    match unit {
        TargetUnit::Minute => add_working_minutes(calendar, from, value),
        TargetUnit::Hour => add_working_minutes(calendar, from, value * 60),
        TargetUnit::Day => add_working_days(calendar, from, value),
        // A month is 21 working days by the standard convention this vertical
        // adopts, because a calendar cannot express a calendar month's variable
        // length and a fixed 30 days would overstate February by a third.
        TargetUnit::Month => add_working_days(calendar, from, value * 21),
    }
}

/// Whether the span from `from` to `to` crosses a holiday.
pub fn crosses_holiday(calendar: &Calendar, from: DateTime<Utc>, to: DateTime<Utc>) -> bool {
    let mut cursor = from.date_naive();
    let end = to.date_naive();
    while cursor <= end {
        if is_holiday(cursor, &calendar.holidays) {
            return true;
        }
        cursor += Duration::days(1);
    }
    false
}

/// The escalation instant, computed in the fixed order.
///
/// 1. `due` is the target's deadline.
/// 2. `shifted` moves the window start by the accumulated pending time.
/// 3. `fires_at` applies the level offset **after** the shift.
///
/// The ordering is the reason a level never fires before its due instant when
/// the customer has been holding the ticket.
pub fn compute_escalation(
    calendar: &Calendar,
    from: DateTime<Utc>,
    value: i64,
    unit: TargetUnit,
    pending_minutes: i64,
    offset_minutes: i64,
) -> DateTime<Utc> {
    let due = compute_due(calendar, from, value, unit);
    // The pending shift extends the promise by the customer-held time, because
    // that time was not the team's to work in.
    let shifted = if pending_minutes > 0 {
        add_working_minutes(calendar, due, pending_minutes)
    } else {
        due
    };
    if offset_minutes > 0 {
        add_working_minutes(calendar, shifted, offset_minutes)
    } else {
        shifted
    }
}

/// Whether a criterion matches the ticket snapshot.
///
/// The operator vocabulary is closed: a new operator is a design change, not
/// configuration, so an unknown operator is treated as not matching rather than
/// as matching.
pub fn criterion_matches(c: &Criterion, snapshot: &TicketSnapshot) -> bool {
    let actual = snapshot.field(&c.field);
    let want = c.value.as_str();
    match c.operator {
        serv8::catalog::contracts::CriterionOperator::Is => actual.as_deref() == Some(want),
        serv8::catalog::contracts::CriterionOperator::IsNot => actual.as_deref() != Some(want),
        serv8::catalog::contracts::CriterionOperator::Contains => {
            actual.as_deref().map(|a| a.contains(want)).unwrap_or(false)
        }
        serv8::catalog::contracts::CriterionOperator::NotContains => {
            actual.as_deref().map(|a| !a.contains(want)).unwrap_or(true)
        }
        serv8::catalog::contracts::CriterionOperator::Begins => actual
            .as_deref()
            .map(|a| a.starts_with(want))
            .unwrap_or(false),
        serv8::catalog::contracts::CriterionOperator::Ends => actual
            .as_deref()
            .map(|a| a.ends_with(want))
            .unwrap_or(false),
        serv8::catalog::contracts::CriterionOperator::Regex => {
            regex_lite_matches(actual.as_deref(), want)
        }
        serv8::catalog::contracts::CriterionOperator::NotRegex => {
            !regex_lite_matches(actual.as_deref(), want)
        }
        serv8::catalog::contracts::CriterionOperator::Exists => actual.is_some(),
        serv8::catalog::contracts::CriterionOperator::NotExists => actual.is_none(),
        serv8::catalog::contracts::CriterionOperator::Under => {
            actual.as_deref().map(|a| a.contains(want)).unwrap_or(false)
        }
        serv8::catalog::contracts::CriterionOperator::NotUnder => {
            actual.as_deref().map(|a| !a.contains(want)).unwrap_or(true)
        }
        serv8::catalog::contracts::CriterionOperator::IsEmpty => actual
            .as_deref()
            .map(|a| a.trim().is_empty())
            .unwrap_or(true),
        serv8::catalog::contracts::CriterionOperator::Before => {
            date_compare(actual.as_deref(), want, |a, b| a < b)
        }
        serv8::catalog::contracts::CriterionOperator::After => {
            date_compare(actual.as_deref(), want, |a, b| a > b)
        }
        serv8::catalog::contracts::CriterionOperator::DateIs => {
            date_compare(actual.as_deref(), want, |a, b| a == b)
        }
        serv8::catalog::contracts::CriterionOperator::DateIsNot => {
            date_compare(actual.as_deref(), want, |a, b| a != b)
        }
    }
}

/// A deliberately small pattern matcher.
///
/// A full regular-expression engine in the authorization-adjacent selection path
/// is a denial-of-service surface, so the supported pattern language is the one
/// service policies actually use: literal text with `*` wildcards and `?` for one
/// character. An unsupported construct simply does not match, which fails toward
/// the fallback rule rather than toward an unintended commitment.
fn regex_lite_matches(actual: Option<&str>, pattern: &str) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    wildcard_match(actual.as_bytes(), pattern.as_bytes())
}

fn wildcard_match(text: &[u8], pattern: &[u8]) -> bool {
    // Iterative wildcard match: linear, no allocation, no backtracking blowup.
    let (mut t, mut p) = (0usize, 0usize);
    let (mut star, mut resume) = (None::<usize>, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            t += 1;
            p += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            resume = t;
            p += 1;
        } else if let Some(s) = star {
            p = s + 1;
            resume += 1;
            t = resume;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn date_compare(
    actual: Option<&str>,
    want: &str,
    cmp: impl Fn(chrono::NaiveDate, chrono::NaiveDate) -> bool,
) -> bool {
    let (Some(a), Ok(b)) = (
        actual.and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()),
        chrono::NaiveDate::parse_from_str(want, "%Y-%m-%d"),
    ) else {
        return false;
    };
    cmp(a, b)
}

/// The ticket facts a selection rule and an escalation criterion read.
#[derive(Debug, Clone, Default)]
pub struct TicketSnapshot {
    /// Incident or service request.
    pub request_type: Option<String>,
    /// Priority 1 to 4.
    pub priority: Option<u8>,
    /// The catalogue item.
    pub item_id: Option<String>,
    /// The channel it arrived on.
    pub channel: Option<String>,
    /// The requester's group.
    pub requester_group: Option<String>,
}

impl TicketSnapshot {
    /// Read a named field.
    pub fn field(&self, name: &str) -> Option<String> {
        match name {
            "request_type" => self.request_type.clone(),
            "priority" => self.priority.map(|p| p.to_string()),
            "item_id" => self.item_id.clone(),
            "channel" => self.channel.clone(),
            "requester_group" => self.requester_group.clone(),
            _ => None,
        }
    }
}

/// Whether every criterion (AND) or any criterion (OR) holds.
///
/// A level with no criteria returns `true`: it fires purely on its offset.
pub fn criteria_hold(
    criteria: &[Criterion],
    logic: CriteriaLogic,
    snapshot: &TicketSnapshot,
) -> bool {
    if criteria.is_empty() {
        return true;
    }
    match logic {
        CriteriaLogic::And => criteria.iter().all(|c| criterion_matches(c, snapshot)),
        CriteriaLogic::Or => criteria.iter().any(|c| criterion_matches(c, snapshot)),
    }
}

/// The outcome of resolving which commitment applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionOutcome {
    /// The commitment that applies, when one did.
    pub service_level_id: Option<uuid::Uuid>,
    /// The rule that selected it.
    pub rule_id: Option<uuid::Uuid>,
    /// Whether the fallback did the selecting.
    pub via_fallback: bool,
}

/// A rule as the resolver sees it.
#[derive(Debug, Clone)]
pub struct RuleInput {
    /// The rule.
    pub id: uuid::Uuid,
    /// Its order.
    pub ordinal: i32,
    /// The commitment it selects.
    pub service_level_id: uuid::Uuid,
    /// How its criteria combine.
    pub logic: CriteriaLogic,
    /// When it matches.
    pub criteria: Vec<Criterion>,
    /// The unconditional fallback.
    pub is_fallback: bool,
}

/// Resolve the commitment: first matching rule in order, else the fallback.
///
/// A rule with no criteria and no fallback flag is treated as not matching, so a
/// half-configured rule cannot select a commitment by accident; only the declared
/// fallback is unconditional.
pub fn resolve_commitment(rules: &[RuleInput], snapshot: &TicketSnapshot) -> SelectionOutcome {
    let mut ordered: Vec<&RuleInput> = rules.iter().filter(|r| !r.is_fallback).collect();
    ordered.sort_by_key(|r| r.ordinal);

    for rule in ordered {
        if !rule.criteria.is_empty() && criteria_hold(&rule.criteria, rule.logic, snapshot) {
            return SelectionOutcome {
                service_level_id: Some(rule.service_level_id),
                rule_id: Some(rule.id),
                via_fallback: false,
            };
        }
    }
    if let Some(fallback) = rules.iter().find(|r| r.is_fallback) {
        return SelectionOutcome {
            service_level_id: Some(fallback.service_level_id),
            rule_id: Some(fallback.id),
            via_fallback: true,
        };
    }
    SelectionOutcome {
        service_level_id: None,
        rule_id: None,
        via_fallback: false,
    }
}

/// Which metric a request type and priority pair resolves to.
///
/// Present so a caller cannot mistake one promise for another: the three metrics
/// are independent, and a ticket can be comfortably inside its resolution target
/// while already in breach of its response target.
pub fn is_independent_metric(metric: Metric) -> bool {
    matches!(metric, Metric::Tto | Metric::Ttu | Metric::Ttr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serv8::catalog::contracts::{CalendarSegment, Holiday};

    fn weekday_calendar() -> Calendar {
        // Monday to Friday, 09:00 to 17:00.
        let segments = (1..=5)
            .map(|d| CalendarSegment {
                day_of_week: d,
                begins_at_secs: 9 * 3600,
                ends_at_secs: 17 * 3600,
            })
            .collect();
        Calendar {
            id: uuid::Uuid::nil(),
            name: "business".into(),
            timezone: "UTC".into(),
            is_default: true,
            segments,
            holidays: vec![],
        }
    }

    fn at(y: i32, m: u32, d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
    }

    #[test]
    fn a_weekend_is_not_working_time() {
        let cal = weekday_calendar();
        // Friday 2026-11-27 16:00 + 2 working hours lands Monday, not Saturday.
        let due = compute_due(&cal, at(2026, 11, 27, 16), 2, TargetUnit::Hour);
        assert_eq!(due.weekday(), Weekday::Mon);
    }

    #[test]
    fn a_perpetual_holiday_recurs_annually() {
        let cal = Calendar {
            holidays: vec![Holiday {
                name: "new year".into(),
                begins_on: NaiveDate::from_ymd_opt(2000, 1, 1).unwrap(),
                is_perpetual: true,
            }],
            ..weekday_calendar()
        };
        assert!(is_holiday(
            NaiveDate::from_ymd_opt(2027, 1, 1).unwrap(),
            &cal.holidays
        ));
        assert!(!is_holiday(
            NaiveDate::from_ymd_opt(2027, 1, 2).unwrap(),
            &cal.holidays
        ));
    }

    #[test]
    fn a_holiday_has_no_working_windows() {
        let cal = Calendar {
            holidays: vec![Holiday {
                name: "closure".into(),
                begins_on: NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
                is_perpetual: false,
            }],
            ..weekday_calendar()
        };
        let window = windows_for(NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(), &cal);
        assert!(window.windows.is_empty());
    }

    #[test]
    fn a_three_day_target_lands_at_the_end_of_the_third_working_day() {
        let cal = weekday_calendar();
        // Monday 09:00 plus three working days is Wednesday 17:00.
        let due = compute_due(&cal, at(2026, 11, 23, 9), 3, TargetUnit::Day);
        assert_eq!(due.weekday(), Weekday::Wed);
        assert_eq!(due.time(), NaiveTime::from_hms_opt(17, 0, 0).unwrap());
    }

    #[test]
    fn working_day_arithmetic_is_not_elapsed_hours() {
        let cal = weekday_calendar();
        let from = at(2026, 11, 23, 9); // Monday 09:00
        let day_due = compute_due(&cal, from, 3, TargetUnit::Day);
        // The naive reading of "three days" is 72 elapsed working hours. On an
        // eight-hour working day that is nine working days, not three, which is
        // exactly why the unit selects the arithmetic rather than scaling it.
        let naive_hours = compute_due(&cal, from, 72, TargetUnit::Hour);
        assert_ne!(day_due, naive_hours);
        assert_eq!(day_due.weekday(), Weekday::Wed);
        assert_eq!(naive_hours.weekday(), Weekday::Thu);
    }

    #[test]
    fn the_escalation_offset_applies_after_the_pending_shift() {
        let cal = weekday_calendar();
        let from = at(2026, 11, 23, 9);
        let no_pending = compute_escalation(&cal, from, 4, TargetUnit::Hour, 0, 60);
        let with_pending = compute_escalation(&cal, from, 4, TargetUnit::Hour, 120, 60);
        // Customer-held time pushes the escalation later, never earlier.
        assert!(with_pending > no_pending);
    }

    #[test]
    fn an_escalation_without_pending_is_due_plus_offset() {
        let cal = weekday_calendar();
        let from = at(2026, 11, 23, 9);
        let due = compute_due(&cal, from, 4, TargetUnit::Hour);
        let fires = compute_escalation(&cal, from, 4, TargetUnit::Hour, 0, 0);
        assert_eq!(fires, due);
    }

    #[test]
    fn empty_criteria_fire_on_offset_alone() {
        assert!(criteria_hold(
            &[],
            CriteriaLogic::And,
            &TicketSnapshot::default()
        ));
    }

    #[test]
    fn and_requires_every_criterion_and_or_requires_one() {
        use serv8::catalog::contracts::CriterionOperator;
        let criteria = vec![
            Criterion {
                field: "priority".into(),
                operator: CriterionOperator::Is,
                value: "1".into(),
            },
            Criterion {
                field: "channel".into(),
                operator: CriterionOperator::Is,
                value: "email".into(),
            },
        ];
        let snapshot = TicketSnapshot {
            priority: Some(1),
            channel: Some("portal".into()),
            ..Default::default()
        };
        assert!(!criteria_hold(&criteria, CriteriaLogic::And, &snapshot));
        assert!(criteria_hold(&criteria, CriteriaLogic::Or, &snapshot));
    }

    #[test]
    fn wildcard_patterns_match_without_a_regex_engine() {
        assert!(wildcard_match(b"prod-db-01", b"prod-*"));
        assert!(wildcard_match(b"prod-db-01", b"prod-db-0?"));
        assert!(!wildcard_match(b"prod-db-01", b"staging-*"));
        assert!(wildcard_match(b"anything", b"*"));
    }

    #[test]
    fn resolution_prefers_the_first_matching_rule_then_the_fallback() {
        use serv8::catalog::contracts::CriterionOperator;
        let rules = vec![
            RuleInput {
                id: uuid::Uuid::from_u128(1),
                ordinal: 1,
                service_level_id: uuid::Uuid::from_u128(11),
                logic: CriteriaLogic::And,
                criteria: vec![Criterion {
                    field: "priority".into(),
                    operator: CriterionOperator::Is,
                    value: "1".into(),
                }],
                is_fallback: false,
            },
            RuleInput {
                id: uuid::Uuid::from_u128(2),
                ordinal: 2,
                service_level_id: uuid::Uuid::from_u128(22),
                logic: CriteriaLogic::And,
                criteria: vec![],
                is_fallback: false,
            },
            RuleInput {
                id: uuid::Uuid::from_u128(3),
                ordinal: 99,
                service_level_id: uuid::Uuid::from_u128(33),
                logic: CriteriaLogic::And,
                criteria: vec![],
                is_fallback: true,
            },
        ];
        let p1 = TicketSnapshot {
            priority: Some(1),
            ..Default::default()
        };
        let outcome = resolve_commitment(&rules, &p1);
        assert_eq!(outcome.service_level_id, Some(uuid::Uuid::from_u128(11)));
        assert!(!outcome.via_fallback);

        let p3 = TicketSnapshot {
            priority: Some(3),
            ..Default::default()
        };
        let outcome = resolve_commitment(&rules, &p3);
        assert_eq!(outcome.service_level_id, Some(uuid::Uuid::from_u128(33)));
        assert!(outcome.via_fallback);
    }

    #[test]
    fn no_matching_rule_and_no_fallback_yields_no_commitment() {
        let rules = vec![RuleInput {
            id: uuid::Uuid::from_u128(1),
            ordinal: 1,
            service_level_id: uuid::Uuid::from_u128(11),
            logic: CriteriaLogic::And,
            criteria: vec![Criterion {
                field: "priority".into(),
                operator: serv8::catalog::contracts::CriterionOperator::Is,
                value: "1".into(),
            }],
            is_fallback: false,
        }];
        let outcome = resolve_commitment(&rules, &TicketSnapshot::default());
        assert_eq!(outcome.service_level_id, None);
    }

    #[test]
    fn a_holiday_in_the_span_is_reported() {
        let cal = Calendar {
            holidays: vec![Holiday {
                name: "closure".into(),
                begins_on: NaiveDate::from_ymd_opt(2026, 11, 25).unwrap(),
                is_perpetual: false,
            }],
            ..weekday_calendar()
        };
        assert!(crosses_holiday(
            &cal,
            at(2026, 11, 23, 9),
            at(2026, 11, 27, 17)
        ));
        assert!(!crosses_holiday(
            &cal,
            at(2026, 11, 26, 9),
            at(2026, 11, 27, 17)
        ));
    }
}

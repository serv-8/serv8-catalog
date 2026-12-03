# Serv8:Catalog - Service Portfolio & Service Level Service

**Website: [serv.sentin8.dev](https://serv.sentin8.dev/)** - the product pages, the design of record per service, and the security model.

## Summary

Serv8:Catalog is the vertical's definition plane: the service catalogue (SPM) and
the contract records (SLM) - customer SLAs, internal OLAs, and supplier
underpinning contracts, their **targets**, their escalation levels, and their
shared calendars.

## Motivation

Every other ITSM process needs one answer before it can do anything: what service
is this, and what did we promise? Without a machine-readable catalogue every
downstream process invents its own service list, and SLA arithmetic is
reimplemented per tool. One definition plane, resolved through a cached public
API, keeps the answer single-valued.

## Architecture & High-Level Design

```mermaid
graph TD
    SO["Service owner"] -->|"write"| ITEM["catalogue item<br/>pipeline -> live -> retired"]
    ITEM --> SL["service level (commitment)<br/>sla | ola | uc"]
    SL --> TG["service target<br/>metric x request type x priority"]
    SL --> LV["escalation levels<br/>(offset + criteria + actions)"]
    SL --> CAL["calendar<br/>segments + holidays"]
    ITEM --> WF["request workflow + schema"]
    SL -->|"deadline helper"| CONS["consumers: ops · ticket"]
    ITEM -->|"outbox events"| BUS["Sentin8:Bus"]
    BUS -->|"delta"| CONS
    CONS -->|"boot snapshot + per-request cache"| ITEM
```

## Key Traits and Data Structures

- `CatalogueItem`: code, name, lifecycle, owner group, eligibility rule, parent.
- `ServiceLevel`: the commitment. One table with a `kind` discriminator for SLA,
  OLA, and UC. Holds the counterparty and the calendar; holds no time value.
- `ServiceTarget`: the numbers. Metric (`tto` or `ttr`) x request type x
  priority -> value + unit. Separating this from the commitment is what lets one
  contract promise different numbers at different priorities.
- `SlaLevel`: an offset plus a criteria set plus an action set. The criteria
  decide applicability, the actions decide the effect (reassign, observe, notify,
  remind, set SLA status), and the firing instant is the offset applied after the
  pending shift, all through the calendar.
- `SlaSelectionRule`: the ordered rules that decide which commitment applies to a
  ticket, ending in one optional unconditional fallback.
- `Calendar` + `CalendarSegment` + `Holiday`: shared working time, N segments per
  day, holidays including annually recurring ones.
- `CatalogueWorkflow`: the request schema the resolver agent validates against.

## Rationale, Trade-offs, and Alternatives

**Why escalation levels are rules, gated by criteria.** Columns (`level_1_at`,
`level_2_at`) run out at the fifth negotiated level, cannot express a level that
fires on priority, and have no way to say what the level should *do*. A level is
therefore an offset, a criteria set, and an action set.

**Why the commitment and the target are separate tables.** A commitment names a
set of targets and says who it binds; a target is one number for one metric, one
request type, and one priority. One table cannot express a target that varies by
priority, which is the normal commercial shape.

**Why calendars are shared objects.** A calendar is a per-day segment set plus a
holiday set, with link tables. Duplicating hour rows per contract means a holiday
change must be applied everywhere, and gets missed somewhere.

**Why agents cannot write the catalogue.** A contract is a commercial commitment.
An agent may read it to compute a deadline or a breach probability; changing it
stays a human action with a named subject in the audit.

## Internal Implementation & Invariants

- Lifecycle moves forward only; a retired item is replaced, not revived.
- A commitment attaches to a catalogue item, never to a person.
- A commitment holds no time value; targets are keyed by metric, request type and
  priority, and a missing target is a configuration error.
- An escalation level states when it applies as well as what it does.
- A contract's counterparty matches its kind.
- Calendar segments never overlap within a day.
- Retirement is refused while open demand, live assets, or active contracts exist.

## Development

```bash
make build
make enroll
```

## Unresolved Questions / Future Designs

- Managed-service-provider catalogues (several per org).
- Immutable contract revision history rather than in-place update.
- Whether eligibility needs a structured expression language.

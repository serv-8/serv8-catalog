# Serv8:Catalog - Detailed Design Document

> Audience: maintainers and reviewers modifying Service Portfolio and Service
> Level Management. For the vertical context read `../DESIGN.md`; for business
> functionality read `BUSINESS.md`.

## 1. Scope & Context

Serv8:Catalog is the vertical's definition plane. It owns the service
catalogue (SPM) and the service level records (SLM): customer SLAs, internal
OLAs, and supplier underpinning contracts, their **targets**, their escalation
levels, and their calendars.

Every other service resolves "what service is this, which contract applies, what
is its target at this priority, what are its hours" through this service's public
API. No other service reads the `catalog` schema.

The three planes are deliberately separate, because they answer three
different questions:

| Plane | Table | Holds |
|---|---|---|
| Commitment | `service_levels` | The named SLA/OLA/UC, its counterparty, its calendar |
| Target | `service_targets` | The time value, per metric (TTO/TTU/TTR), request type, and priority |
| Escalation | `sla_levels` | An offset, a criteria set, and an action set per level |
| Selection | `sla_selection_rules` | Ordered rules deciding which commitment applies, with one fallback |
| Availability | `calendars` + segments + holidays | The shared business calendar |

A target is not a commitment. The same 4-hour resolution target may serve a gold
and a silver contract at different priorities; the contract is what differs.

**Owns:** `catalog` schema - `catalogue_items`, `service_levels`,
`service_targets`, `sla_levels`, `sla_level_criteria`, `sla_level_actions`,
`sla_selection_rules`, `sla_rule_criteria`, `calendars`, `calendar_segments`,
`holidays`, `calendar_holidays`, `catalogue_workflows`, `outbox`,
`audit_journal`.

**Does not own:** the supplier record a UC points at (`serv8-supplier`), the
customer record an SLA is sold to (`serv8-supplier`), the breach computation
that consumes the contract (`serv8-ops`), the tickets that apply it
(`serv8:ticket`).

### System context

```mermaid
graph TD
    subgraph s8["serv8"]
        CAT["Serv8:Catalog"]
        TKT["Serv8:Ticket"]
        OPS["Serv8:Ops"]
        CMDB["Serv8:CMDB"]
        CHG["Serv8:Change"]
        SUP["Serv8:Supplier"]
        AGT["Serv8:Agent"]
        MCP["Serv8:MCP"]
    end
    subgraph plat["platform"]
        BFF["Sentin8:BFF"]
        AI["Sentin8:AI"]
        BUS["Sentin8:Bus"]
        SYS["Sentin8:Sys"]
        AUTH["Sentin8:Auth"]
        DASH["Sentin8:Dash"]
    end
    HUM["Service owner ·<br/>portfolio manager"]
    HUM -->|"user token via BFF"| BFF
    BFF --> CAT
    AI -->|"M2M: catalogue match"| CAT
    MCP -->|"read-through"| CAT
    CAT -->|"outbox -> produce"| BUS
    BUS -->|"item + sla changes"| TKT
    BUS --> OPS
    BUS --> CMDB
    BUS --> CHG
    CAT -.->|"verify token"| AUTH
    CAT -->|"POST /v1/audit"| SYS
    DASH -->|"SDUI catalogue + SLA pages"| CAT
```

### Container view

```mermaid
graph TD
    subgraph api["API layer"]
        A1["/v1/items"]
        A2["/v1/service-levels"]
        A3["/v1/service-targets"]
        A4["/v1/service-levels/{id}/levels"]
        A5["/v1/calendars"]
        A6["/v1/workflows"]
        A7["/v1/deadline"]
        A8["/v1/admin/*"]
    end
    subgraph dom["Domain layer"]
        D1["lifecycle guard<br/>pipeline -> live -> retired"]
        D2["contract binding<br/>item <- SLA/OLA/UC"]
        D3["target resolution<br/>(metric x type x priority)"]
        D4["escalation condition evaluation"]
        D5["calendar arithmetic<br/>(segments + holidays)"]
    end
    subgraph store["Storage"]
        DB[("catalog schema")]
        OB["catalog.outbox"]
        AJ["catalog.audit_journal"]
    end
    subgraph workers["Workers"]
        ENV["env-init consumer"]
        REL["outbox relay"]
        AU["audit pusher"]
    end
    A1 & A2 & A3 & A4 & A5 & A6 & A7 & A8 --> D1 & D2 & D3 & D4 & D5
    D1 & D2 & D3 & D4 & D5 --> DB
    D2 --> OB
    D1 --> AJ
    ENV --> DB
    REL --> OB
    AU --> AJ
```

## 2. Runtime Architecture

### Catalogue resolution (the hot read)

Every ticket, CI, and change resolves a catalogue item. The read is cached
locally and refreshed by events, never resolved by a synchronous call from
another service's handler.

```mermaid
sequenceDiagram
    autonumber
    participant TKT as Serv8:Ticket
    participant BUS as Sentin8:Bus
    participant CAT as Serv8:Catalog
    participant DB as catalog schema

    Note over TKT: boot: GET /v1/items (M2M, full live set)
    TKT->>CAT: M2M GET /v1/items?state=live
    CAT->>DB: SELECT live items + commitment ids
    CAT-->>TKT: snapshot
    Note over TKT: cached in-process
    CAT->>BUS: outbox -> serv8:catalog:item:updated
    BUS-->>TKT: SSE consume (delta applied to cache)
    Note over TKT: per-request: local cache only
```

### Contract change propagation

```mermaid
sequenceDiagram
    autonumber
    participant SO as Service owner
    participant CAT as Serv8:Catalog
    participant AGT as Serv8:Agent
    participant BUS as Sentin8:Bus
    participant OPS as Serv8:Ops
    participant TKT as Serv8:Ticket
    participant SYS as Sentin8:Sys

    SO->>CAT: PATCH /v1/service-levels/{id} {levels: [...]}
    CAT->>AGT: M2M gate evaluate {risk_class: contract_change}
    AGT-->>CAT: allow (contract change is not gated for humans)
    CAT->>CAT: validate ordering, overlap, hours
    CAT->>CAT: UPDATE + INSERT sla_levels revisions
    CAT->>CAT: outbox serv8:catalog:sla:changed
    CAT->>SYS: POST /v1/audit
    BUS-->>OPS: consume sla:changed
    OPS->>OPS: recompute deadlines for open tickets
    OPS->>BUS: serv8:ops:sla:breach_risk:raised (per at-risk ticket)
    BUS-->>TKT: consume breach risk
    TKT->>TKT: update denormalised deadlines + level
```

### Retirement guard

```mermaid
flowchart TD
    A["POST /v1/items/{id}/retire"] --> B{"open tickets<br/>referencing item?"}
    B -->|yes| C["409 item_has_open_demand<br/>list of ticket ids"]
    B -->|no| D{"live CIs<br/>realising item?"}
    D -->|yes| E["409 item_has_live_assets"]
    D -->|no| F{"active contracts<br/>attached?"}
    F -->|yes| G["409 item_has_active_contracts"]
    F -->|no| H["state -> retired<br/>+ outbox item:retired"]
```

The checks are made by calling the owning services' public count endpoints
(`serv8:ticket`, `serv8:cmdb`, `serv8:catalog` itself). They are **not** made by
reading another service's tables.

## 3. Data Model

```mermaid
erDiagram
    CATALOGUE_ITEMS ||--o{ SERVICE_LEVELS : "covered by"
    CATALOGUE_ITEMS ||--o{ CATALOGUE_WORKFLOWS : "fronted by"
    CATALOGUE_ITEMS }o--o| CATALOGUE_ITEMS : "parent"
    SERVICE_LEVELS ||--o{ SERVICE_TARGETS : "commits to"
    SERVICE_LEVELS ||--o{ SLA_LEVELS : "escalates via"
    SLA_LEVELS ||--o{ SLA_LEVEL_CRITERIA : "fires when"
    SLA_LEVELS ||--o{ SLA_LEVEL_ACTIONS : "then does"
    SERVICE_LEVELS ||--o{ SLA_SELECTION_RULES : "selected by"
    SLA_SELECTION_RULES ||--o{ SLA_RULE_CRITERIA : "matches on"
    SERVICE_LEVELS }o--|| CALENDARS : "operates during"
    CALENDARS ||--o{ CALENDAR_SEGMENTS : "opens"
    CALENDARS ||--o{ CALENDAR_HOLIDAYS : "closes on"
    HOLIDAYS ||--o{ CALENDAR_HOLIDAYS : "applies to"

    CATALOGUE_ITEMS {
        uuid id PK
        text code UK
        text name
        text description
        text lifecycle "pipeline|live|retired"
        text owner_group
        text eligibility_rule
        uuid parent_id FK
        uuid env_id
    }
    SERVICE_LEVELS {
        uuid id PK
        uuid item_id FK
        text kind "sla|ola|uc"
        text name
        text counterparty_kind "customer_group|internal_team|supplier"
        uuid counterparty_id
        uuid calendar_id FK
        uuid slm_id FK "service level management policy (inheritance)"
        uuid env_id
    }
    SERVICE_TARGETS {
        uuid id PK
        uuid service_level_id FK
        text metric "tto|ttr|ttu"
        text request_type "incident|service_request"
        int priority "1-4"
        int value
        text unit "minute|hour|day|month"
        uuid env_id
    }
    SLA_LEVELS {
        uuid id PK
        uuid service_level_id FK
        int ordinal
        int offset_minutes "applied after the due instant"
        text criteria_logic "AND|OR"
        boolean is_active
        uuid env_id
    }
    SLA_LEVEL_CRITERIA {
        uuid id PK
        uuid level_id FK
        text field
        text operator
        text value
        uuid env_id
    }
    SLA_LEVEL_ACTIONS {
        uuid id PK
        uuid level_id FK
        text action
        text value
        uuid env_id
    }
    SLA_SELECTION_RULES {
        uuid id PK
        int ordinal
        uuid service_level_id FK
        text criteria_logic "AND|OR"
        boolean is_fallback
        uuid env_id
    }
    SLA_RULE_CRITERIA {
        uuid id PK
        uuid selection_rule_id FK
        text field
        text operator
        text value
        uuid env_id
    }
    CALENDARS {
        uuid id PK
        text name
        text timezone
        boolean is_default
        text ical_url "holiday feed"
        timestamptz ical_synced_at
        uuid env_id
    }
    CALENDAR_SEGMENTS {
        uuid id PK
        uuid calendar_id FK
        int day_of_week "0-6"
        time begins_at
        time ends_at
        uuid env_id
    }
    HOLIDAYS {
        uuid id PK
        text name
        date begins_on
        date ends_on
        boolean is_perpetual
        uuid env_id
    }
    CALENDAR_HOLIDAYS {
        uuid calendar_id FK
        uuid holiday_id FK
        uuid env_id
    }
    CATALOGUE_WORKFLOWS {
        uuid id PK
        uuid item_id FK
        text request_schema "JSON Schema for request params"
        text fulfilment_kind "agent|manual|flow"
        text fulfilment_ref
        uuid env_id
    }
```

| Table | RLS | Notes |
|---|---|---|
| `catalogue_items` | env-scoped | `code` unique per env; `parent_id` gives the service family tree |
| `service_levels` | env-scoped | One table, `kind` discriminator; a UC references a supplier by id, never by name; holds no time value |
| `service_targets` | env-scoped | The timing plane: `(service_level, metric, request_type, priority)` unique; `metric` admits `tto`, `ttr`, and `ttu` (time to update); `unit` selects the computation mode |
| `sla_levels` | env-scoped | An escalation level: an offset applied **after** the due instant, a criteria set, and an action set. Ordered by `offset_minutes` |
| `sla_level_criteria` | env-scoped | One condition of a level; multiple rows combined by the level's `criteria_logic` |
| `sla_level_actions` | env-scoped | One action of a level; a level may perform several |
| `sla_selection_rules` | env-scoped | Which commitment applies to a ticket: ordered rules, one optional fallback |
| `sla_rule_criteria` | env-scoped | One condition of a selection rule |
| `calendars` | env-scoped | Shared objects; one per env may be `is_default`; optional `ical_url` holiday feed |
| `calendar_segments` | env-scoped | N windows per day, so a split shift is expressible |
| `holidays` | env-scoped | `is_perpetual` for a fixed-date annual holiday |
| `calendar_holidays` | env-scoped | The link; a holiday may serve several calendars |
| `catalogue_workflows` | env-scoped | `request_schema` is the contract the resolver agent validates against |

### Precedence for deadline resolution

The chain has three levels of inheritance. When resolving a ticket's deadline,
the effective calendar is:

1. an explicit per-ticket calendar override, else
2. the applied service level's calendar, else
3. the service level's SLM policy calendar, else
4. the environment default calendar.

The effective target is the `service_targets` row matching the ticket's metric,
request type, and priority under the applied service level. A missing target is a
configuration error and is reported, never defaulted to zero.

### Which commitment applies to a ticket

The applied commitment is not chosen by the catalogue item alone. It is a
resolution step over ordered selection rules, each a criteria set, ending in an
optional unconditional fallback.

```
1. Evaluate `sla_selection_rules` in ordinal order.
2. The first rule whose criteria all match (per its `criteria_logic`) wins.
3. If none match, the rule with `is_fallback = true` applies.
4. If there is no fallback and no match, the ticket has no commitment and its
   deadline columns stay null.
```

The criteria fields are ticket attributes (type, priority, catalogue item,
channel, requester group), so a gold contract can be selected by request type
and a support-tier contract by catalogue item without duplicating contracts.

### Escalation levels are rules with actions

An escalation level is not a threshold column. It is an **offset plus a criteria
set plus an action set**. A single condition and a single action cannot express
a real policy: an escalation that fires when priority is high AND the customer is
an account customer, then reassigns the ticket and notifies a manager, is two
criteria and two actions, not one of each.

Supporting vocabulary, mirroring what a real policy needs:

| Criteria operator | Meaning |
|---|---|
| `is`, `is_not` | Equality |
| `contains`, `not_contains`, `begins`, `ends` | Text matching |
| `regex`, `not_regex` | Pattern |
| `exists`, `not_exists` | Field presence |
| `under`, `not_under` | Hierarchy membership (a group below another) |
| `is_empty` | Empty or unset |
| `before`, `after`, `date_is`, `date_is_not` | Time comparison |

Combined by the level's `criteria_logic` (`AND` / `OR`).

| Action | Effect |
|---|---|
| `assign_user`, `assign_group`, `assign_supplier` | Reassign the ticket |
| `add_observer_user`, `add_observer_group` | Add an observer |
| `add_requester_user`, `add_requester_group` | Add a requester |
| `notify` | Send a notification to a target |
| `remind` | Schedule a repeat reminder |
| `set_sla_status` | Set the SLA status field |

A level may carry zero criteria, in which case it fires purely on elapsed
offset. A level's firing instant is derived through the calendar, in order:

```
due        = calendar.computeEndDate(start, target, waiting = 0)
shifted    = calendar.computeEndDate(due, accumulated_pending)
fires_at   = calendar.computeEndDate(shifted, level.offset_minutes)
```

The ordering matters: the pending clock shifts the window start, and the level
offset is applied after the shift. Applying the offset before the shift would
place an escalation earlier than the due instant whenever the customer had been
holding the ticket, which is both wrong and visible to the customer.

### Unit modes

A target's unit selects the arithmetic, because a calendar-relative promise and
an elapsed-time promise are different promises:

| Unit | Arithmetic |
|---|---|
| `minute`, `hour` | Elapsed working minutes from the calendar |
| `day`, `month` | Whole working days; the due instant lands at the end of the working day, not at N x 24 hours |

A three-business-day target is therefore not expressible as a minute count; it
must resolve through the working-day mode.

## 4. API Surface

| Method | Path | Audience | Authorization | Emits |
|---|---|---|---|---|
| GET | `/v1/items` | user, agent | `serv8:catalog:item:read` | - |
| POST | `/v1/items` | admin, service owner | `serv8:catalog:item:write` | `item:created` |
| PATCH | `/v1/items/{id}` | service owner | `serv8:catalog:item:write` | `item:updated` |
| POST | `/v1/items/{id}/retire` | service owner | `serv8:catalog:item:retire` | `item:retired` |
| GET | `/v1/items/{id}/contracts` | user, agent | `serv8:catalog:item:read` | - |
| GET | `/v1/service-levels/{id}` | user, agent | `serv8:catalog:sla:read` | - |
| POST | `/v1/service-levels` | service owner | `serv8:catalog:sla:write` | `sla:changed` |
| PATCH | `/v1/service-levels/{id}` | service owner | `serv8:catalog:sla:write` | `sla:changed` |
| GET/PUT | `/v1/service-levels/{id}/targets` | service owner | `serv8:catalog:sla:write` | `sla:changed` |
| GET | `/v1/service-levels/{id}/levels` | user, agent | `serv8:catalog:sla:read` | - |
| PUT | `/v1/service-levels/{id}/levels` | service owner | `serv8:catalog:sla:write` | `sla:changed` |
| GET/GET | `/v1/service-levels/{id}/levels/{level_id}/criteria` | service owner | `serv8:catalog:sla:read` | - |
| GET/GET | `/v1/service-levels/{id}/levels/{level_id}/actions` | service owner | `serv8:catalog:sla:read` | - |
| GET/PUT | `/v1/selection-rules` | service owner | `serv8:catalog:sla:write` | `sla:changed` |
| GET/POST | `/v1/calendars` | service owner | `serv8:catalog:sla:write` | `sla:changed` |
| PUT | `/v1/calendars/{id}/segments` | service owner | `serv8:catalog:sla:write` | `sla:changed` |
| POST | `/v1/calendars/{id}/ical-sync` | service owner, cron | `serv8:catalog:calendar:write` | - |
| GET/POST | `/v1/holidays` | service owner | `serv8:catalog:sla:write` | `sla:changed` |
| PUT | `/v1/items/{id}/workflow` | service owner | `serv8:catalog:item:write` | `item:updated` |
| GET | `/v1/items/{id}/workflow` | user, agent | `serv8:catalog:item:read` | - |
| POST | `/v1/resolve-commitment` | M2M (ticket) | `serv8:catalog:sla:read` | - |
| POST | `/v1/escalation-plan` | M2M (ops) | `serv8:catalog:sla:read` | - |
| GET | `/v1/deadline` | M2M (ops, ticket) | `serv8:catalog:sla:read` | - |
| GET | `/v1/admin/ui/{page}` | Dash | `serv8:catalog:admin:ui:read` | - |

### The three evaluation endpoints

**`POST /v1/resolve-commitment`** takes a ticket snapshot (type, priority,
catalogue item, channel, requester group) and returns the commitment that applies
plus the rule that matched it. It is the single implementation of the selection
precedence, so the ticket service records a decision rather than guessing.

**`POST /v1/escalation-plan`** takes a commitment and returns its active levels
with their criteria and actions, so `serv8:ops` evaluates the schedule in one
place rather than reconstructing the policy from partial reads.

**`GET /v1/deadline`** is the single business-hours calculator. Given a
commitment, a start instant, a metric, a request type, a priority, and an
accumulated pending duration, it returns the due instant, the escalation instant
for a named level, and whether the result crossed a holiday. It applies the
unit mode: `minute` and `hour` are elapsed working minutes, `day` and `month`
resolve to the end of the Nth working day. `serv8:ops` and `serv8:ticket` both
use it, so no consumer reimplements calendar arithmetic or the day-mode rule.

The computation order is fixed: due instant first, then the pending shift, then
the level offset.

## 5. Cross-Cutting Concerns

- **Authorization.** Catalogue and contract mutations are human actions with
  `serv8:catalog:*` scopes and a Shield role check. An agent may read the
  catalogue but never write it: a contract change is a commercial decision.
- **Retirement guard** is a three-way cross-service check made over public APIs,
  sequenced to avoid a partial state: the item state flips only after all three
  pass, in one transaction with the local outbox row.
- **Audit.** Every contract revision writes an `audit_journal` row with the
  before and after level set, so a rate dispute is answerable.
- **Cache warming.** `GET /v1/items?state=live` is the documented snapshot
  endpoint every consumer uses at boot.

## 6. Failure Modes & Recovery

```mermaid
flowchart TD
    A["contract revision commit"] --> B["outbox sla:changed"]
    B --> C{"relay produce"}
    C -->|ok| D["ops consumes<br/>recomputes deadlines"]
    C -->|fail| E["retry with backoff<br/>row retained"]
    D -->|handler error| F["no ACK, redeliver"]
    F -->|budget exhausted| G["DLQ"]
    H["consumer boot snapshot"] -->|catalog unreachable| I["serve last persisted snapshot<br/>+ stale banner; tickets still work"]
```

- **Catalog unavailable at a consumer boot.** The consumer serves its last
  persisted snapshot with a staleness flag. New tickets cannot resolve a
  catalogue item and are parked as `unclassified` rather than guessed.
- **Retirement check race.** Another service could open a ticket between the
  count and the flip. The check is a guard rail, not a hard constraint; a ticket
  opened in that window references a retired item and the ticket consumer's
  `item:retired` handling re-routes it.

## 7. Concurrency & Performance Model

- Capped pool of 3. Reads dominate; the live snapshot is served from a
  materialised view refreshed on write.
- Level ordering is validated in application code under the row lock of the
  parent service level, so two concurrent `PUT .../levels` cannot interleave into
  an inconsistent ordering.
- Cache in consumers is their concern; this service publishes deltas.

## 8. Invariants, Insecure-Defaults Rejected, Unsafe Rationale

1. A catalogue item's lifecycle moves forward only: `pipeline -> live ->
   retired`. A retired item cannot be revived; a new item is created.
2. A contract attaches to a catalogue item, never to a person.
3. A service level holds no time value; the target lives in `service_targets` and
   is keyed by metric, request type, and priority.
4. `(service_level, metric, request_type, priority)` is unique in
   `service_targets`, so a deadline lookup is single-valued.
5. A missing target for an applied service level is a configuration error, never
   a zero deadline.
6. `sla_levels.ordinal` is unique and gap-free per service level, and levels are
   ordered by `offset_minutes`.
7. A level's criteria rows combine by its `criteria_logic`; a level with no
   criteria fires purely on its offset.
8. Every level criteria operator is from the declared vocabulary, and a
   `under`/`not_under` operand names a real hierarchy node.
9. A level action references either a real subject or a real notification
   target; an action naming a group outside the environment is refused.
10. Exactly one commitment applies to a ticket, resolved by ordered selection
    rules then the fallback, and the resolution is recorded on the ticket so a
    later reviewer can see which rule matched.
11. A selection rule set has at most one `is_fallback` rule, and it has no
    criteria.
12. A target's `metric` is `tto`, `ttr`, or `ttu`; a `day` or `month` unit target
    resolves through the working-day mode rather than elapsed minutes.
13. A service level's `counterparty_id` matches its `kind`: a UC references a
    supplier, an SLA a customer group, an OLA an internal team.
14. Calendar segments for one day never overlap within a calendar.
15. A holiday marked `is_perpetual` recurs annually on its month and day.
16. An iCal import never deletes a holiday at all. It adds and updates
    feed-sourced rows, and a date the feed stops publishing is counted and left
    in place. The two reasons a date leaves a feed - the publisher withdrew it
    or the publisher broke - are indistinguishable from here, and deleting on
    the second opens a day the business had closed without anyone noticing. A
    human removes a holiday; a feed may only add one.
17. An item cannot be retired with open demand, live assets, or active
    contracts. The checks are ordered from cheapest to resolve to most
    expensive, and the first blocker is reported alone: an operator whose
    service still has open tickets has a ticket problem, and listing the assets
    as well invites fixing the wrong thing first. A check that cannot be
    completed refuses the retirement, because a wrong refusal costs a delay and
    a wrong pass costs an item that cannot be revived.
18. Only a human may write the catalogue, a contract, a target, a calendar, or a
    rule.
19. `request_schema` is valid JSON Schema; an invalid schema is refused at
    write. A non-object root is refused, because a request is a document, and a
    `required` entry naming no declared property is refused, because no request
    could ever satisfy it and the contract would fail every submission with
    nothing to show the requester.

No `unsafe`.

## 9. Testing Strategy

| Layer | Covers |
|---|---|
| Unit | Lifecycle guard, escalation condition evaluation, target resolution by metric/type/priority, calendar arithmetic across timezones, DST and holidays, counterparty-kind validation |
| Integration | RLS, retirement guard against stubbed owners, delta event correctness, snapshot endpoint parity, deadline helper parity with the ops computation |
| Drift | Table parity; contract kinds match the design; the deadline helper's precedence order matches the documented chain |
| E2E | Create item, attach SLA with two targets (incident/TTR/p2 and incident/TTO/p2), verify a ticket receives both deadlines across a weekend and a holiday |

## 10. Open Questions

- Managed-service-provider catalogues: several per org, or one per environment.
- Whether contract revisions should be versioned rows (an immutable history)
  rather than updated in place. Today revisions are audited but not queryable as
  a series.
- Whether the eligibility rule needs a structured expression language or stays a
  free-text policy reference resolved by Shield.
- Whether an SLM policy (the shared target/calendar bundle) is worth exposing as
  its own API resource, given the three-level calendar and target chain. Today it
  is a nullable FK
  on `service_levels`.
- Whether `priority_is` conditions should admit a range (`1-2`) rather than a
  single value.

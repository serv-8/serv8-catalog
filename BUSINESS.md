# Serv8:Catalog - Business Requirements & Functionality

> Audience: product owners and business analysts. For architecture read
> `README.md`; for wire-level detail read `DESIGN.md`.

## 1. Business Purpose

Serv8:Catalog gives the organisation one authoritative answer to "what services do
we offer, and what have we promised for each".

- A machine-readable catalogue of live, pipeline, and retired services.
- Customer SLAs, internal OLAs, and supplier contracts bound to the services they
  cover.
- Condition-gated escalation levels and shared calendars that make deadline arithmetic correct.
- A request workflow per service, with a schema that agents and forms validate
  against.

## 2. Business Scope (What the Service Provides)

| Capability | What the business gets |
|---|---|
| Service register | Every service with lifecycle state, owning group, eligibility, and hierarchy |
| Commitment register | SLA (customer), OLA (internal team), UC (supplier) bound to a service, each with its own counterparty |
| Target register | The time numbers per commitment: metric (time-to-own, time-to-resolve) x request type (incident, service request) x priority, in minutes or hours |
| Escalation | Ordered levels, each an offset plus a criteria set plus an action set: the criteria decide when it fires (field comparisons combined by AND or OR), the actions decide what happens (reassign to a person, group, or supplier; add an observer; notify; remind; set SLA status) |
| Calendars | Shared working-time calendars with per-day segments and a holiday set (including annually recurring holidays) |
| Request workflows | A declared request schema and fulfilment kind per service |
| Deadline helper | One shared business-hours calculation, applying the calendar precedence chain, that every consumer uses |
| Retirement guard | A service cannot be retired while demand, assets, or contracts remain |

### What the service does NOT own (business boundary)

| Concern | Owner |
|---|---|
| The supplier record a UC points at | Serv8:Supplier |
| The customer group an SLA is sold to | Serv8:Supplier |
| Breach computation over the contract | Serv8:Ops |
| The tickets that apply the contract | Serv8:Ticket |

## 3. Business Capabilities

| Capability | Business rule |
|---|---|
| Register a service | Lifecycle starts at pipeline; only a live service receives new demand |
| Retire a service | Refused while open tickets, live CIs, or active contracts reference it |
| Attach a commitment | Attached to a service, never to a person; kind determines the counterparty |
| Define targets | The timing number is a target keyed by metric, request type, and priority; the commitment itself carries no time value |
| Define escalation | Ordered, gap-free levels; each level states when it applies (elapsed percentage, priority, or status) and what it does |
| Define calendars | Segments never overlap within a day; a perpetual holiday recurs annually |
| Change a commitment | A human action; the revision is audited with before and after |
| Resolve a service | Consumers read a boot snapshot plus deltas, never a synchronous chain |

## 4. Business Events (Outbound)

| Event | Fires when |
|---|---|
| `serv8:catalog:item:created` | A service is registered |
| `serv8:catalog:item:updated` | Lifecycle, ownership, eligibility, or workflow changes |
| `serv8:catalog:item:retired` | A service is retired |
| `serv8:catalog:sla:changed` | A contract or its escalation levels change |

## 5. Business Rules & Invariants

1. A catalogue item's lifecycle only moves forward.
2. A commitment attaches to a service, not to a person.
3. A commitment holds no time value; the target lives separately, keyed by
   metric, request type, and priority.
4. A missing target is a configuration error, never a zero deadline.
5. Escalation levels are ordered and gap-free, and each states when it applies as
   criteria plus what it does as actions.
6. Exactly one commitment applies to a ticket, chosen by the ordered selection
   rules then the fallback, and the choice is recorded so it can be reviewed.
7. An escalation action names a real subject or notification target; an action
   pointing outside the environment is refused.
8. A commitment's counterparty matches its kind.
9. Calendar segments do not overlap within one day.
10. A service cannot be retired with open demand, live assets, or active contracts.
11. Only a human writes the catalogue, a commitment, a target, a calendar, or a
    rule.
12. A request schema must be valid JSON Schema.
13. A holiday imported from an external feed never deletes a manually entered
    holiday.

## 6. Target-User Roles & Use Cases

| Role | Use case |
|---|---|
| Service owner | Register a service, define its SLAs and OLAs, retire it when unused |
| Portfolio manager | Review usage and ticket volume, decide on new or retired services |
| Service desk agent | Read the catalogue to classify a ticket correctly |
| AI agents | Read the catalogue to classify, and the contract to reason about deadlines |

## 7. KPIs / Success Criteria

| KPI | Target |
|---|---|
| Live services with an attached commitment | 100 percent of customer-facing services |
| Commitments with a target for every priority they serve | 100 percent |
| Deadlines computed correctly across weekends, holidays, and split shifts | 100 percent in the tested scenarios |
| Retirements blocked while demand remains | 100 percent (no orphaned demand) |
| Commitment changes with an audit record | 100 percent |
| Deadline computations using the shared helper | 100 percent (no duplicate arithmetic) |

## 8. Dependencies & Reliance on Other Services

| Dependency | Reliance | Degradation |
|---|---|---|
| Serv8:Ticket | Open-demand check at retirement | Retirement check refuses; no partial retire |
| Serv8:CMDB | Live-asset check at retirement | Retirement check refuses |
| Sentin8:Auth | Identity for human contract changes | Contract changes cannot be authorized |
| Sentin8:Bus | Delta propagation to consumers | Consumers serve a stale snapshot briefly |

## 9. Acceptance Criteria

1. A service can be registered, made live, and attached to an SLA.
2. The SLA can carry an incident/TTR/p2 target of 4 hours, an incident/TTO/p2
   target of 1 hour, and an incident/TTU/p2 target of 2 hours, so a ticket
   resolves three different deadlines from one commitment.
3. A ticket raised against that service receives all three deadlines, computed
   across a weekend and a public holiday from the attached calendar.
4. A three-business-day target resolves to the end of the third working day, not
   to 72 elapsed hours.
5. An escalation level with two criteria joined by AND fires only when both hold;
   the same level joined by OR fires when either holds.
6. An escalation level that reassigns to a group does so when it fires, and a
   level with no criteria fires purely on its offset.
7. A commitment is selected by the first matching selection rule, and the matched
   rule is recorded on the ticket.
8. A ticket matching no rule uses the fallback; with no fallback it carries no
   commitments.
9. Retiring a service with an open ticket is refused with the ticket listed.
10. A commitment change propagates to open tickets as updated deadlines.
11. Escalation levels cannot be reordered into a gap.
12. A supplier contract cannot reference a customer group.
13. A ticket for a priority with no target is reported as a configuration error,
    not given a zero deadline.
14. A holiday imported from an external feed is added without deleting a
    manually entered holiday.

## 10. Open Business Questions

- Managed-service-provider catalogues with overlapping contracts.
- Whether contract revisions should be queryable as a series.
- Whether the eligibility rule needs a structured expression language.

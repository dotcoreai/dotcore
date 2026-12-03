# Scheduling

Scheduling pauses and wakes model deployments automatically, by scheduling rules you set. The model
scheduler owns the rules and decides when a deployment pauses or wakes. The inference controller
still carries out every lifecycle change.

Code: `backend/core/src/scheduler/`.

## Capabilities

- Create, inspect, edit and delete scheduling rules, apart from the deployments they target.
- Pause a local model deployment automatically once it has served no request for a time you choose,
  so its memory is free for other work.
- Wake a paused deployment when a request reaches one of its routes, and have that request served
  once the deployment is ready, whether a rule or you paused it.
- Keep a sleeping model listed to inference clients
  ([inference](inference.md#waking-a-sleeping-route)).
- See, for each rule, which of its deployments are sleeping or waking, and when each pauses next.

## Architecture

```mermaid
flowchart TB
  API["Management API"] -->|"rule changes, reads"| MS["Model scheduler"]
  MS -->|"rules, own repository"| SS["Site store"]
  R["Inference router"] -->|"request activity, wake signals"| MS
  MS -.->|"wake outcomes, wakeable deployments"| R
  MS -->|"pause, resume"| IC["Inference controller"]
  IC -->|"readiness, lifecycle state"| MS
  IC -->|"eligible targets"| R
  MS -.->|"sleeping members"| RM["Route manager"]
```

- The model scheduler owns scheduling rules and every automatic pause and wake decision.
- The inference router records request activity per deployment, signals wakes and holds requests
  while a deployment wakes ([inference](inference.md#waking-a-sleeping-route)).
- The inference controller carries out each pause and resume as an ordinary lifecycle change
  ([models](models.md)).
- The route manager shows a sleeping member's availability from what the scheduler tells it.

### Pausing an idle deployment

```mermaid
sequenceDiagram
  participant R as Inference router
  participant MS as Model scheduler
  participant IC as Inference controller
  R->>MS: Request activity per deployment
  MS->>MS: Idle time reached, nothing in flight or waiting
  MS->>R: Deployment closed to new requests
  MS->>IC: Pause
  IC->>R: Deployment no longer an eligible target
```

The scheduler pauses a deployment once its idle rule's idle time has passed with no request.

- Idle time counts from the later of the deployment's last finished request and the moment it
  became ready. A request in flight, or one waiting for it, keeps it awake.
- Request activity lives in memory on the site manager, which sees every public request. After the
  site manager restarts, idle time counts from the restart.
- The scheduler pauses only a ready deployment. It never pauses one that is already paused, being
  torn down, starting or failed.
- Before it asks for the pause, the scheduler closes the deployment to new requests, in the same
  step that confirms none is in flight. The router admits no request to a closed deployment and
  treats a request for it as one for a sleeping deployment, so an idle pause never cuts off an
  admitted request.
- A pause by a rule is an ordinary lifecycle change, with a new lifecycle generation. It looks like
  a pause by hand.

### Waking on request

```mermaid
sequenceDiagram
  participant C as Inference client
  participant R as Inference router
  participant MS as Model scheduler
  participant IC as Inference controller
  C->>R: Request by route name
  R->>R: No group has a ready member
  R->>MS: Wake signal with the route's candidate members
  MS->>R: Wake outcome to watch, or not wakeable
  MS->>IC: Resume, once per deployment
  IC->>R: Eligible target once ready
  R->>C: Answer, or unavailable when the wake ends without one
```

The router signals a wake and holds the request
([inference](inference.md#waking-a-sleeping-route)). The scheduler picks the deployment to wake and
resumes it through the inference controller.

- The router hands the scheduler the route's members that could serve the request, in fallback
  order. The scheduler wakes the first one an idle rule wakes on request, or answers that none is
  wakeable.
- Any paused deployment whose idle rule wakes on request wakes, whether a rule or the operator
  paused it. A deployment still pausing is resumed.
- Several signals for the same deployment cause one resume, and all of them watch the same outcome.
- A resume is an ordinary lifecycle change through the inference controller, with a new lifecycle
  generation.
- A wake ends when the deployment becomes ready, when it fails, when the controller refuses the
  resume, or when the deployment is torn down or paused by hand while it wakes. The router answers
  its waiting requests from that end.
- A wake that fails leaves the deployment failed until you act
  ([models](models.md#running-a-local-deployment)). The scheduler never retries it or pauses it
  again.
- A client that stops waiting never cancels the wake.

## Resources

### Scheduling rule

- Has an identity that's never reused, a display name, a kind with its settings, and the model
  deployments it targets.
- Targets local model deployments explicitly, by identity. Never upstream deployments, routes,
  labels or queries.
- A deployment is targeted by at most one rule of each kind. Rules never merge.
- Stands apart from its deployments: a rule never changes a deployment's configuration or snapshot.
- Its name, settings and targets can change. A change applies only to the version of the rule its
  author read, so concurrent edits never overwrite each other.
- Lives until you delete it. Tearing down a deployment, or forcing the removal of its node, removes
  it from every rule ([sites](sites.md#invariants)). A rule left with no targets stays.
- Kept with the site's desired state, so it survives restarts. Never part of a node view.
- Its reads carry each target's status from the scheduler's live state: sleeping, waking, waiting
  requests and when it pauses next.

Kinds:

- Idle rule: an optional idle time after which its deployments pause, and whether a request wakes
  them. A rule that neither pauses nor wakes is rejected. Without an idle time it only wakes: you
  pause by hand, and requests wake.

A deployment is sleeping when it's paused and an idle rule that wakes on request targets it.

## Components

### Model scheduler

#### Responsibilities

- Own scheduling rules: validation, acceptance, reads and live watches.
- Make every automatic pause and wake decision in one place, so two decisions never act on the same
  deployment at once.
- Pick which deployment wakes for a route's request, and keep one resume per deployment.
- Tell the router which deployments are wakeable, and the route manager which members are sleeping,
  so neither reads rules.

#### Boundaries

- Acts on deployments only through the inference controller's lifecycle interface, the same pause
  and resume the management API uses. The controller stays the only owner of deployment lifecycle,
  readiness and serving eligibility.
- Never reads or writes other owners' records, such as deployments, routes or node views.
- Stays off the live request path. A wake is a signal the router never waits on: a held request
  waits only for an eligible target or the end of the wake, so neither the scheduler nor the
  controller is on the path.
- Never checks fit, and never places or moves a deployment. A wake runs no fit check
  ([machines](machines.md#occupancy)).

#### Interfaces

- Receive: rule creation, edits, deletion and reads through the management API.
- Receive: request activity per deployment, and wake signals with a route's candidate members, from
  the router.
- Receive: deployment readiness and lifecycle state from the inference controller.
- Provide: pause and resume requests to the inference controller.
- Provide: a wake outcome for each signal, or not wakeable, and the wakeable deployments, to the
  router.
- Provide: sleeping members to the route manager, for route availability.
- Provide: rules with each target's status to clients.

#### State

- Rules, in the site store through its own repository, with the site's desired state.
- Request activity and wakes in progress, in memory on the site manager only. A restart forgets
  them.

## Invariants

- The inference controller stays the only owner of deployment lifecycle. Every automatic pause and
  resume is an ordinary lifecycle change.
- An idle pause never cuts off a request already admitted.
- The router and the route manager never read rules, and rules never change a deployment's
  configuration.

## Future direction

- Swap groups: a rule kind that keeps at most a set number of its deployments active, and pauses
  others before it wakes a requested one.
- Wake options on a rule: answer at once with a hint to retry while the deployment keeps waking, for
  clients that retry; or wait for this deployment even when a fallback is ready.
- Speed-aware routing: choose between waking a fast sleeping deployment and serving a slower ready
  one by when each would finish ([inference](inference.md#open-decisions)).

## Open decisions

- Whether the model scheduler enforces fit before it wakes or swaps a deployment
  ([machines](machines.md#open-decisions)).

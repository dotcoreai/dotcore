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
- Let deployments that share memory take turns in a swap group: a request for a paused one pauses
  just enough of the others to make room, then wakes it.
- Keep a sleeping model listed to inference clients
  ([inference](inference.md#waking-a-sleeping-route)).
- See, for each rule, which of its deployments are draining, sleeping or waking, and when each
  pauses next.

## Architecture

```mermaid
flowchart TB
  API["Management API"] -->|"rule changes, reads"| MS["Model scheduler"]
  MS -->|"rules, own repository"| SS["Site store"]
  R["Inference router"] -->|"request activity, wake signals, drained"| MS
  MS -.->|"wake outcomes, wakeable deployments, closes"| R
  MS -->|"pause, resume"| IC["Inference controller"]
  IC -->|"readiness, lifecycle state changes"| MS
  IC -->|"serving targets"| R
  MS -.->|"sleeping members"| RM["Route manager"]
  CAP["Capacity component"] -->|"fit as if members released"| MS
```

- The model scheduler owns scheduling rules and every automatic pause and wake decision.
- The inference router records request activity per deployment, signals wakes and holds requests
  while a deployment wakes ([inference](inference.md#waking-a-sleeping-route)).
- The inference controller carries out each pause and resume as an ordinary lifecycle change
  ([models](models.md)).
- The route manager shows a sleeping member's availability from what the scheduler tells it.
- The capacity component tells the scheduler whether a swap group member fits beside the running
  ones ([machines](machines.md#capacity-component)).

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
  IC->>R: Deployment no longer a serving target
```

The scheduler pauses a deployment once its idle rule's idle time has passed with no request.

- Idle time counts from the later of the deployment's last finished request and the moment it
  became ready. A request in flight, or one waiting for it, keeps it awake.
- Request activity lives in memory on the site manager, which sees every public request. After the
  site manager restarts, idle time counts from the restart.
- The scheduler pauses only a ready deployment. It never pauses one that is already paused, being
  torn down, starting or failed.
- Before it asks for the pause, the scheduler closes the deployment to new requests, in the same
  step that confirms none is in flight. The router holds requests for a closed deployment
  ([inference](inference.md#waking-a-sleeping-route)).
- The scheduler never idle-pauses a member a swap has closed.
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
  R->>R: No group has a ready member, or the route waits for an earlier one
  R->>MS: Wake signal with the route's candidate members
  MS->>R: Wake outcome to watch, or not wakeable
  MS->>IC: Resume, once per deployment
  IC->>R: Serving target once ready
  R->>C: Answer, or unavailable when the wake ends without one
```

The router signals a wake and holds the request
([inference](inference.md#waking-a-sleeping-route)). The scheduler picks the deployment to wake and
resumes it through the inference controller.

- The router hands the scheduler the route's members that could serve the request, in fallback
  order. The scheduler wakes the first one a rule wakes on request, or answers that none is
  wakeable. A candidate already waking is picked over one whose wake would pause it.
- Any paused deployment a rule wakes on request wakes, whether a rule or the operator paused it. A
  deployment still pausing is resumed.
- A swap group member makes room first ([waking a swap group member](#waking-a-swap-group-member)).
- A background wake, signaled while a fallback serves the request, wakes the member like a held
  wake: a swap group member makes room first, so a sleeping primary comes back. It's skipped only
  for a member a running swap closed, which is pausing on purpose.
- A wake a request is held for is never a background wake, even when a fallback is ready and the
  route waits for the earlier member ([inference](inference.md#waking-a-sleeping-route)). It may
  pause other members, that fallback included.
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

### Waking a swap group member

```mermaid
sequenceDiagram
  participant R as Inference router
  participant MS as Model scheduler
  participant CAP as Capacity component
  participant IC as Inference controller
  R->>MS: Wake signal for a paused member
  MS->>CAP: Fits if these members released their memory?
  CAP->>MS: Fits, exceeds or unknown
  MS->>R: Close the members to pause
  R->>MS: Each member drained
  MS->>IC: Pause each drained member
  IC->>MS: Each member paused, failed or gone
  MS->>IC: Resume the requested member
  IC->>R: Serving target once ready
```

Before a paused swap group member wakes, the scheduler pauses just enough of the group's other
members to make room for it.

- Membership alone makes a paused member wake on request. An idle rule on the same deployment only
  adds its idle pause.
- Only ready members that share a memory pool with the requested member pause
  ([machines](machines.md#memory-pool)). Members on different nodes never pause each other.
- The scheduler plans the swap before any pause. It adds members least recently used first until
  the capacity component says the requested member fits as if they released what they hold.
  A member serving requests counts as the most recently used. Among members never used since the
  site manager started, the earliest ready comes first, then identity.
- The plan reads the members' own measured use and claims, so a memory reading that lags behind a
  pause never changes it.
- Fit chooses who pauses and never refuses a wake. When nothing makes the member fit, or fit is
  unknown, every sharing member pauses and the member wakes anyway. When the node's memory can't
  be read at all, a wake with held requests resumes the member without pausing anyone, and a wake
  no request waits for is skipped.
- A member that is waking, or has held requests, is never chosen to pause. A member already pausing
  for its idle rule counts as released.
- A chosen member is closed to new requests, its admitted requests finish, then it pauses.
- The scheduler records whether an idle pause or a swap closed a member. Only that one reopens it.
- The requested member resumes only once every member paused for it has stopped: its node confirms
  it paused, removed, or failed in a way that ended its process, even if the node goes silent
  after. A refused pause ends the wait for that member, and the wake goes on.
- A member a running swap closed stays committed to it. A request for it is held and wakes it after
  that swap, never beside the member swapped in.
- One swap runs per node at a time. Other wakes on that node wait their turn, and each is planned
  when its turn starts. A waiting wake is dropped once no held request waits for it, or, for a background
  wake, once its wait limit passes.
- A swap ends at its earliest held request's deadline, or at the wait limit for a background wake.
  Members not yet paused then reopen, and its held requests end as the router decides
  ([inference](inference.md#waking-a-sleeping-route)): a ready later member serves them, or they
  are unavailable with the reason the wait ended.

- Swap groups act only on wakes. A resume by hand, or a new deployment that overfills memory,
  pauses no one.
- A launch that fails after a swap stays failed until you act, and the members paused for it stay
  asleep.
- When the site manager restarts during a swap, members already paused stay asleep and the
  requested member isn't woken. The next request for it wakes it.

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
- Holds what pauses and wakes its deployments, and which of them may pause for another. Which
  member serves a request stays route policy, including whether a request waits for a sleeping
  member while a later one is ready ([inference](inference.md#inference-route)).
- Its reads carry each target's status from the scheduler's live state: draining, sleeping, waking,
  waiting requests and when it pauses next.

Kinds:

- Idle rule: an optional idle time after which its deployments pause, and whether a request wakes
  them. A rule that neither pauses nor wakes is rejected. Without an idle time it only wakes: you
  pause by hand, and requests wake.
- Swap group: the deployments that take turns in memory.

A deployment is sleeping when it's paused and a rule wakes it on request: an idle rule that wakes
on request, or a swap group. A member is draining while a swap holds it closed and its admitted
requests finish.

## Components

### Model scheduler

#### Responsibilities

- Own scheduling rules: validation, acceptance, reads and live watches.
- Make every automatic pause and wake decision in one place, so two decisions never act on the same
  deployment at once.
- Pick which deployment wakes for a route's request, and keep one resume per deployment.
- Plan each swap: which members pause and when the woken member starts, one swap per node at a
  time.
- Tell the router which deployments are wakeable, and the route manager which members are sleeping,
  so neither reads rules.

#### Boundaries

- Acts on deployments only through the inference controller's lifecycle interface, the same pause
  and resume the management API uses. The controller stays the only owner of deployment lifecycle,
  readiness and serving eligibility.
- Never reads or writes other owners' records, such as deployments, routes or node views.
- Stays off the live request path. A wake is a signal the router never waits on: a held request
  waits only for a serving target or the end of the wake, so neither the scheduler nor the
  controller is on the path.
- Reads fit only from the capacity component, and only to choose which swap group members pause.
  Never places or moves a deployment.

#### Interfaces

- Receive: rule creation, edits, deletion and reads through the management API.
- Receive: request activity per deployment, and wake signals with a route's candidate members, from
  the router.
- Receive: when a closed deployment has no admitted request left, from the router.
- Receive: deployment readiness and lifecycle state from the inference controller, as it changes.
- Receive: whether a member fits its target as if chosen members released what they hold, from the
  capacity component ([machines](machines.md#capacity-component)).
- Provide: pause and resume requests to the inference controller.
- Provide: a wake outcome for each signal, or not wakeable, and the wakeable deployments, to the
  router.
- Provide: closes and reopens of a deployment to new requests, to the router.
- Provide: sleeping members to the route manager, for route availability.
- Provide: rules with each target's status to clients.

#### State

- Rules, in the site store through its own repository, with the site's desired state.
- Request activity, wakes and swaps in progress, waiting wakes and who closed each deployment, in
  memory on the site manager only. A restart forgets them.

## Invariants

- The inference controller stays the only owner of deployment lifecycle. Every automatic pause and
  resume is an ordinary lifecycle change.
- A pause by a rule never cuts off a request already admitted.
- The router and the route manager never read rules, and rules never change a deployment's
  configuration.

## Future direction

- Swap group options: a minimum time a member runs before a swap may pause it, and a cap on how
  many members run at once.
- Answer early: answer a request after a short wait, or at once, with a time to retry while the
  deployment keeps waking, for clients that retry.
- Speed-aware routing: choose between waking a fast sleeping deployment and serving a slower ready
  one by when each would finish ([inference](inference.md#open-decisions)).

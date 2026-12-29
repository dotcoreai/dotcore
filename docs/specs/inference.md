# Inference

An inference route is the callable name clients use. Its members are model deployments. The route
manager owns routes, and the inference router carries every request to a selected deployment.

Code: `backend/core/src/route_manager/`, `backend/core/src/router/`,
`backend/core/src/inference/` (engine-neutral inference contracts).

## Capabilities

- Call models by stable route names, never catalog model or deployment identities. You can open
  individual routes to [callers without credentials](access.md#calling-a-model).
- Use OpenAI-compatible model discovery, Chat Completions, and stateless Responses with text,
  client-defined function tools and supported image inputs. Supported models keep their reasoning
  output separate.
- Ask for a thinking effort by OpenAI's effort level names. A local model whose configuration
  declares its thinking gets its closest level, the same on every engine that serves it
  ([choosing a thinking effort](#choosing-a-thinking-effort)). Upstream providers get the level as
  sent.
- Ask decision requests: typed questions answered with per-option probabilities from one model pass,
  through the System One and OpenAI Decisions formats.
- Expose a deployment directly under its own route, or keep it hidden in other routes. Route
  membership doesn't care whether a deployment is local or upstream.
- Create, inspect, rename, enable, disable and delete routes. See their membership and
  availability, and why a route or member is unavailable, without exposing provider credentials.
  An upstream model's ID isn't private.
- Use ordered fallback groups and selection among eligible deployments, within bounded retry safety.
- Call a sleeping model: the request wakes it and is served once it's ready
  ([scheduling](scheduling.md)).
- Choose whether to wait for an earlier member to wake or reconnect when a later one is ready.
- Get connection information and integration examples for a route.
- Share a route with a friend's Dotcore site, which calls it under its own name and sees its state
  ([serving a shared route](#serving-a-shared-route)).

## Architecture

```mermaid
flowchart TB
  C["Inference client"] --> API["Inference API"] --> R["Inference router"]
  RS["Receiving site"] --> SHE["Share entry point"] -->|"by route identity"| R
  IC["Inference controller"] -->|"identity, eligibility, capabilities"| RM["Route manager"]
  RM -.->|"route policy"| R
  IC -.->|"serving targets"| R
  R -->|"friend readiness checks"| IC
  APP["Application deployment"] -.->|"links by route identity"| RM
  R -->|"in process or peer endpoint"| EIR["Hosting node: engine integration registry"]
  EIR -->|"local binding"| W["Engine workload"]
  R -->|"upstream transport"| UP["Upstream endpoint"]
  R -->|"request metrics, lifecycle updates and request batches"| OBS["Observability"]
  R -->|"request activity, wake signals, drained"| MS["Model scheduler"]
  MS -.->|"wake outcomes, wakeable deployments, closes"| R
  MS -.->|"sleeping members"| RM
```

- The route manager owns routes: identity, callable names, membership, routing policy and
  availability.
- The inference router carries live requests from the inference API. It applies the route policy to
  the serving targets, dispatches to a node-hosted or upstream serving target, and records request
  metrics, request batches and the lifecycle of each request.
- The inference controller publishes the deployments a route can use ([models](models.md)).
- The model scheduler pauses idle deployments, wakes sleeping ones and swaps members of a swap
  group ([scheduling](scheduling.md)).
- The share entry point hands the router requests for the one route a model share allows
  ([access](access.md#sharing-a-model)).

### Serving a request

```mermaid
sequenceDiagram
  participant C as Inference client
  participant API as Inference API
  participant R as Inference router
  participant N as Hosting node
  participant UP as Upstream endpoint
  C->>API: Request by route name
  API->>R: Internal contract
  R->>R: Resolve route, admit member
  R->>R: Join to serving target
  alt Node-hosted
    R->>N: Invoke binding
    N->>R: Answer
  else Upstream
    R->>UP: Upstream transport
    UP->>R: Answer
  end
  R->>C: Answer streams back
```

The router resolves the route, admits the request to an eligible member, and invokes it. Only
requests the inference API accepted reach it ([access](access.md#calling-a-model)).

- Public requests resolve by route name, never by catalog model or deployment identity.
- Chat and decision requests travel as inference request kinds through one pipeline. Each public wire
  format decodes into one API-agnostic internal contract per kind, which travels through route
  admission, peer calls and engine invocation unchanged by wire shape.
- A request is admitted only to route members whose engine configuration declares its kind, and
  image input when it carries an image. A kind or image input no member declares is an invalid
  request; a friend's model declares image input only as its sharing site last reported it
  ([models](models.md#adding-a-friends-model)). With no ready member, the route is unavailable unless
  it can [wake a sleeping member](#waking-a-sleeping-route) or
  [check an unreachable friend's model](#refreshing-a-friends-model).
- The router checks each picture and the whole request against the selected local deployment's
  limits. Each occurrence counts, including pictures in earlier turns. The total pixel budget uses
  the original dimensions, before any engine resizing. The router rejects an over-limit request
  rather than dropping pictures or trying another member.
- Decision requests are non-streaming and text-only. Upstream models serve chat only.
- The model list shows each route's context per request: the smallest among its serving targets,
  each counting the context it started with ([models](models.md#running-a-local-deployment)), else
  the value its deployment declares. A started value wins even above its declared one. With no value
  from a serving target, it is the smallest its members declare. The router never enforces it; the
  engine applies its own limit.
- The router joins the route's selected deployment identity to the controller's serving target.
  Source-private dispatch data is exposed only after selection.
- Platform-owned request semantics are validated at every entry point. Bounded engine-specific
  generation controls travel only to the admitted serving target and carry no routing, endpoint,
  credential or deployment authority. A thinking effort value is checked on the hosting node,
  against the admitted serving target ([choosing a thinking effort](#choosing-a-thinking-effort)).
- The router invokes the hosting node's binding after route admission, in process when the node
  shares the router's process, or through the node's authenticated peer endpoint. It never sends
  inference through the runtime.
- Bindings never cross process boundaries, and the runtime backend's identity never selects router
  behavior.
- The site manager's router selects among serving targets before dispatching an exact deployment to
  its hosting node. The hosting node applies its local binding and owns no route lookup
  or fallback policy.
- The local binding chooses the request's thinking effort and writes it in its engine's form
  ([choosing a thinking effort](#choosing-a-thinking-effort)). The router and peers carry the
  level the client sent.

### Choosing a thinking effort

```mermaid
flowchart LR
  REQ["Requested level, or no level"] --> CH["Hosting node: local binding chooses"]
  DECL["Serving target's thinking declaration, from its deployment snapshot"] --> CH
  CH -->|"nothing, off, one of the model's levels, or on"| ENC["Engine adapter's writer"]
  ENC -->|"the engine's form"| W["Engine workload"]
```

Clients name a thinking effort with OpenAI's effort levels, weakest to strongest: none, minimal,
low, medium, high, xhigh and max. Each model that thinks has its own subset under its own names, and
each engine takes them in its own form. The hosting node's local binding turns the requested level
into one the serving target's model has, from the serving target's thinking declaration
([catalog](catalog.md#model-local-engine-configuration)). Its engine adapter's writer then puts that
choice in the form its engine takes ([runtime](runtime.md#engine-integration-registry)).

- A level the model has is used as is. A level it lacks rounds up to the next stronger level it has;
  a level above its strongest gets its strongest.
- `none` turns thinking off where the model can. A model that can't gets its weakest level.
- A model that only turns thinking on or off turns it off for `none` and on for every other level.
- A request that names no level gets nothing added: the model's own default applies.
- The choice depends only on the request and the declaration, so one request gets the same level of
  a model on every local engine that serves it.
- Where an engine can't force thinking on, turning thinking on leaves the template's default, so an
  on and off declaration holds there only for templates that default to on.
- On a serving target with a declaration, a value that isn't a well-known level is accepted only
  when it is one of the template's own values the declaration lists, its off value included. It is
  used as the level or off form it names, and written like any other choice. Any other value is an
  invalid request.
- On a serving target with a declaration, a client that sets thinking through its own
  engine-specific template settings keeps them whole: the binding sends them as given, adds no level
  and drops the requested one. Otherwise the binding adds its choice beside the client's other
  template settings.
- A serving target without a declaration gets the requested value unchanged, as do upstream serving
  targets. Each engine or provider then owns its names.
- The choice is made per attempt on the hosting node, so a fallback to another serving target
  chooses again for that serving target. On a route whose members declare differently, a value one
  member declares may be refused on another.

### Waking a sleeping route

```mermaid
flowchart TB
  REQ["Request resolved to a route"] --> Q{"Any group has a ready member?"}
  Q -->|"yes"| W{"Route waits, and an earlier group has a wakeable member?"}
  W -->|"no"| SERVE["Serve from the ready member"]
  SERVE -.->|"sleeping members of earlier groups"| BG["Background wake signal"]
  W -->|"yes"| CAP
  Q -->|"no"| CAP{"Waiting requests within bounds?"}
  CAP -->|"no"| RDY{"Any group has a ready member?"}
  CAP -->|"yes"| SIG["Wake signal to the model scheduler"]
  SIG -->|"not wakeable"| RDY
  SIG -->|"wake outcome"| HOLD["Hold the request"]
  HOLD -->|"member ready"| ADMIT["Admit and serve"]
  HOLD -->|"wake ends without it, or wait limit passes"| RDY
  HOLD -->|"client cancels"| STOP["Stop waiting, the wake continues"]
  RDY -->|"yes"| SERVE
  RDY -->|"no"| NA["Unavailable"]
```

When a route's members are [sleeping](scheduling.md#scheduling-rule), the router signals the model
scheduler to wake one and holds the request until a member is ready.

- A route says what happens when an earlier member is sleeping and a later group has a ready
  member: use the ready member, the default, or wait for it to wake.
- When the route uses the ready member, the router holds a request only when no group of its route
  has a ready member for it. Otherwise it serves the request from the ready member at once, in
  fallback order, and signals a background wake for sleeping members of earlier groups, so a
  sleeping primary comes back. The scheduler may skip a background wake
  ([scheduling](scheduling.md#waking-on-request)).
- When the route waits for it to wake, a request a later group could serve is held while the first
  wakeable sleeping member of the earlier groups wakes, exactly like a request no member can serve.
  It's a held wake, not a background wake. With no wakeable sleeping member in an earlier group, the
  ready member serves at once.
- Waiting works only across fallback groups. A ready member in the same group as a sleeping one
  serves at once, whatever the route says.
- When the hold ends without the earlier member ready, because the wake failed, the wait limit
  passed or waiting requests are past their bound, a ready member serves the request as if the
  route used the ready member.
- In a swap group, a held wake may pause other members that share its memory, the ready fallback
  included ([scheduling](scheduling.md#waking-a-swap-group-member)). If that wake then fails or
  outlasts the wait limit, no member may be ready, and the request is unavailable.
- Requests for a deployment the scheduler closed to new requests before a pause are held like those
  for a sleeping member, never refused, while its admitted requests finish.
- A held request can follow edits to its route. If the route is deleted, the request never moves to
  a replacement, even if it has the same name.
- It hands the scheduler the route's members that could serve the request, by request kind and
  declared capabilities, in fallback order. It never reads rules or desired state: the scheduler
  picks the member to wake.
- A wake signal never waits on the scheduler or the inference controller. A held request waits only
  for a serving target or the end of the wake.
- A held request waits at most a wait limit. Waiting requests are bounded per deployment and in
  total. Past that bound a request is served by a ready member, or is unavailable at once, so held
  requests never stop ready deployments from serving.
- A held request with no ready member left is unavailable when the wake ends without a ready member
  or the wait limit passes, and its answer says why the wait ended. A client's cancellation ends its
  own wait, never the wake.
- A fallback after an availability refusal during a request never wakes.
- The time a request is held is measured apart from request latency and time to first output. A
  hold a later member answered and a request that runs out of time waiting each have their own
  outcome.
- Model discovery lists routes the caller may use with a ready or sleeping member, so clients
  still offer a sleeping model.

### Refreshing a friend's model

```mermaid
flowchart LR
  REQ["Initial admission"] --> PICK["Pick by fallback group and route preference"]
  PICK -->|"eligible friend"| OWNER["Model owner checks discovery"]
  OWNER -->|"verified"| READY["Serving targets"]
  PICK -->|"request waits"| HOLD["One bounded hold"]
  READY --> HOLD
  HOLD -->|"check ends or limit passes"| AGAIN["Admit from current ready members"]
```

A request to an unreachable friend's model can ask the receiving model owner to
[check it early](models.md#adding-a-friends-model). A reachable friend whose model is sleeping
receives the request normally. Only the friend's site can wake that model.

- Pick by fallback group, from members that can serve the request kind and input. A ready member
  in the same group wins. If both a sleeping local member and a friend can recover in that group,
  prefer the local wake.
- When a later group can serve, the default is to use it at once and ask for the earlier check in
  the background. A route that prefers waiting holds for the earlier member instead. With no
  ready member, either preference can hold for the first eligible recovery.
- A friend check uses the existing limits on waiting requests. It has a short deadline within the
  request and hold limits. Cancellation frees the caller's place without stopping the check.
- After a check or timeout, admit again against the same route's current membership and serving
  targets. Use a ready fallback, or answer unavailable. Don't start a second hold, extend a local
  hold, or send the request twice.
- Only initial admission on the receiving site can ask for a check. Fallback after dispatch is
  attempted never asks for one. Model discovery does not treat an offline friend as ready or
  sleeping.

### Serving a shared route

```mermaid
flowchart LR
  RS["Receiving site"] -->|"shared name, share token"| SHE["Share entry point"]
  SHE -->|"route identity"| R["Inference router"]
  RM["Route manager"] -.->|"route policy, availability"| R
  R -->|"local members only"| N["Hosting node"]
  R -->|"answer under the shared name"| RS
```

A request through a model share is served like any other request to its route, kept to that one
route from entry to dispatch.

- The share entry point serves model discovery and chat requests only.
- It turns the shared name into the route's identity before the route is resolved, so a request
  for any other name never wakes, holds or reaches anything. The router resolves and admits by that
  identity, through holds and fallback, and dispatches only a local member of that route. It never
  asks for a friend's readiness check.
- Answers carry the shared name, which is the route's own name unless you picked another.
- An engine's client error reaches the friend as is, since it describes their own request; an
  engine's server error is replaced by a fixed message, so your host's details never leave.
- Normal wake rules apply: a request through a share wakes a sleeping member and, in a swap group,
  may pause your other running members ([waking a sleeping route](#waking-a-sleeping-route)).
  Sharing a route tells you so.
- Model discovery through a share always lists exactly the shared route, even when it is
  unavailable, so the receiving site can show why. It gives the shared name, the route's state
  (ready, sleeping, starting or unavailable), its context per request and whether it takes image
  input. It never shows deployments, members, nodes or hardware.
- The receiving site reads that state on every health check, so it can tell when your model wakes
  and so when it's in use.

### Retry and fallback

```mermaid
flowchart TB
  A["Attempt a serving target"] --> Q1{"Public output committed?"}
  Q1 -->|"yes"| STAY["No change of serving target"]
  Q1 -->|"no, attempt failed"| Q2{"Failure kind"}
  Q2 -->|"invalid request"| INV["No fallback"]
  Q2 -->|"other engine rejection"| KEEP["Status kept, message in safe error envelope"]
  Q2 -->|"availability or identity refusal before dispatch"| NEXT{"Unattempted serving target left?"}
  Q2 -->|"engine refuses the kind before any work"| NEXT
  NEXT -->|"yes"| A
  NEXT -->|"no"| STOP["No further attempt"]
```

- No change of serving target after public output commits.
- No repeat of a deployment already attempted.
- One provider request per upstream attempt.
- An invalid request is never eligible for fallback, wherever it's detected. Only an availability or
  identity refusal before dispatch may move to another serving target.
- An engine adapter may classify an engine rejection it recognizes as a platform invalid request,
  answered with a platform message. Other rejections keep their status, with their message passed
  through the platform's safe error envelope.
- An engine that doesn't serve the request kind refuses before doing any work, which is safe to fall
  back from.

### Publishing a node-hosted serving target

```mermaid
flowchart LR
  EV["Fresh readiness evidence: hosting node, declared generation, this deployment"] -->|"publishes"| T["Serving target"]
  T -->|"evidence expires"| EXP["Serving target expired"]
  T -->|"node incarnation ends"| EXP
  T -->|"contact lapses past the silence bound"| EXP
  T -->|"binding revoked"| REV["Revoked, terminal"]
  CS["Stream closed, or unrelated view change"] -.->|"no effect"| T
```

- A node-hosted deployment becomes a serving target only from fresh readiness evidence from its
  hosting node, for the declared deployment generation, scoped to that deployment.
- The serving target expires with that evidence, with the node's incarnation, or when contact lapses
  past the node's silence bound.
- A closed node control stream and unrelated changes to the node's view don't revoke it, so a stream
  interruption doesn't cancel requests in flight.
- Revoking a binding is terminal.
- Each engine start gets a new binding, even when it restarts in place with the same workload, so a
  request sent for an earlier start is refused before dispatch, which is safe to fall back from.

### Publishing request lifecycles

```mermaid
sequenceDiagram
  participant R as Inference router
  participant OBS as Observability: recent request history
  R->>OBS: Request started, once its route resolves
  opt Held while a member wakes
    R->>OBS: Hold ended
  end
  loop Each attempt
    R->>OBS: Attempt dispatched to a deployment
    R->>OBS: First content
    R->>OBS: Attempt finished, with its outcome and measurements
  end
  R->>OBS: Request finished, with its outcome and measurements
```

The router tells observability where each public request stands, so you can follow a route's
recent requests and a deployment's recent attempts as they run
([storage](storage.md#keeping-recent-requests)).

- A request is recorded from the moment its route resolves, waiting included. A request refused
  before its route is known has no route, and is never recorded under one.
- Each request gets an identity from the router when its route resolves. It is never derived from
  the client's request, its headers or its caller, and never becomes a metric label.
- Each dispatch to a deployment is an attempt of that request, numbered in order. A request that
  falls back keeps its identity, and each attempt keeps its own outcome: a failed attempt ends
  while its request goes on. A route counts the request once; each deployment counts its own
  attempt.
- Updates come at lifecycle steps only: start, end of a hold, dispatch, first content, and the
  outcome. Never one per token.
- Every request and attempt ends exactly once: success, failure, cancellation, rejection or a timed
  out wait, the same outcomes as its metrics. Its measurements follow the same rules as its
  metrics.
- Updates carry the route and deployment identities, the times, the outcome, token counts and
  timings. Never prompts, replies, credentials, headers, failure text or the caller's identity.
- Publishing never waits and never changes a response. An update that can't be taken at once is
  dropped and counted, never retried on the request path.

## Resources

### Inference route

- Has an identity that's never reused, a callable name, members, a routing policy, availability and
  status.
- References deployments. Deployments and catalog models aren't directly callable.
- Anonymous access is an explicit property of the route, not its name or any deployment. It covers
  all fallback groups. New routes start protected on protected sites.
- Exposing an upstream to anonymous callers requires confirmation, including when adding or
  changing a destination behind an open route. A friend's model requires the same confirmation
  even on an open site. The serving destination must match the one approved.
- Its routing policy includes what happens when an earlier member is sleeping: use the ready member,
  or wait for it to wake ([waking a sleeping route](#waking-a-sleeping-route)).
- Apps link a route by identity ([apps](apps.md#linking-a-route)).

## Components

### Route manager

#### Responsibilities

- Own route identity, callable names, membership, routing policy, availability and status.
- Show a sleeping member's availability as sleeping, waking on request.
- Show an enabled route as available when a text-capable member is ready or sleeping, since a
  request wakes a sleeping member. A sleeping member counts with the capabilities its deployment
  declares, and stays unavailable itself until it's ready. A disabled route is never available.

#### Boundaries

- Stays off the live request path.
- Never sees source-private endpoints, credentials or dispatch data.
- Never reads scheduling rules.
- Never sees model shares. The share entry point maps a share to its route identity.

#### Interfaces

- Receive: deployment identity, eligibility and capabilities from the inference controller.
- Receive: sleeping members from the model scheduler.
- Provide: route policy to the router.

### Inference router

#### Responsibilities

- Orchestrate live inference bytes, cancellation, upstream protocol transport and transient request
  selection.
- Apply route manager policy to the inference controller's serving targets, and dispatch node-hosted
  serving targets in process or through an authenticated peer endpoint, and upstream serving targets
  through upstream transport.
- Measure request and per-attempt latency, outcome and token metrics for every public request, and
  record them through observability ([storage](storage.md#recording-metrics),
  [invariants](storage.md#invariants)).
- Publish each public request's lifecycle to observability's recent request history
  ([publishing request lifecycles](#publishing-request-lifecycles)).
- Report each chat attempt, including each fallback, on the node-hosted deployment it reached.
  Attribute it only if the hosting node reports the same engine start at dispatch and completion
  ([telemetry](telemetry.md#recording-an-engine-start)).
- Record each deployment's request activity, from admission until its answer ends and across
  fallback attempts, for the model scheduler. Admit no request to a deployment the scheduler closed
  to new requests, and tell the scheduler once its admitted requests have finished
  ([scheduling](scheduling.md#waking-a-swap-group-member)).
- Signal wakes and hold requests while a sleeping member wakes, within bounds
  ([waking a sleeping route](#waking-a-sleeping-route)).

#### Boundaries

- Owns neither desired state nor readiness.
- Never reads scheduling rules and never pauses or resumes a deployment. It signals wakes, and the
  model scheduler decides.

#### Interfaces

- Receive: route policy from the route manager, and serving targets from the inference controller,
  with the engine start and ready time each hosting node reports for them.
- Receive: requests by route name from the inference API, and by route identity from the share
  entry point.
- Receive: wake outcomes, the wakeable deployments, and closes and reopens, from the model
  scheduler.
- Provide: request activity, wake signals, and when a closed deployment has no admitted request
  left, to the model scheduler.
- Provide: request metrics and request lifecycle updates, to observability.

## Invariants

- The route manager, the inference controller and the model scheduler stay off the live request
  path.
- Public route identity is preserved while source-private endpoint and credential details stay
  isolated.
- Dispatch authority and revocation are scoped to the selected deployment. Changing one serving
  target never revokes another.
- Connection guidance is distinct from a live inference client, and never promises the endpoint is
  reachable.

## Future direction

- An Anthropic Messages-compatible endpoint on the same routes, bounded like the OpenAI-compatible
  surface.
- Durable Responses storage and continuation, hosted tools, structured outputs and Conversations.
- Batch inference: queued and off-peak work, progress, durable results, and capacity shared with live
  serving.
- Session affinity: the router passes a client's session identity, such as a coding agent's
  session, to engines that use it to keep each conversation's cache, so concurrent sessions don't
  evict each other.

## Open decisions

- Entitlement integration, serving-state persistence and remote exposure.
- Routing beyond bounded safe fallback, and external-provider authority.
- Batch inference ownership, scheduling and result retention.

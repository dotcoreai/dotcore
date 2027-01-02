# Models

A model deployment is one deployed model: a local workload on one target, or an upstream endpoint.
The inference controller owns model deployments, from intent to serving eligibility.

Code: `backend/core/src/model/` (inference controller, resolution, engine adapters),
`backend/core/src/telemetry/` (telemetry records). Model recommendations are on the
[recommendations](recommendations.md) page.

## Capabilities

- Deploy, pause, resume and tear down each deployment, or let scheduling rules pause and wake it
  ([scheduling](scheduling.md)).
- Create independently managed deployments of the same model, each with its own configuration and
  execution target.
- Use profiles as presets, and override typed options, engine parameters and expert launch arguments
  when you create a deployment.
- Get model recommendations for your use cases across the site's targets
  ([recommendations](recommendations.md)).
- See which configured targets can run each profile, and narrow the catalog to profiles whose fit
  allows them there.
- See advisory memory estimates for a configuration when measured evidence exists, and its fit on
  each target.
- Inspect a deployment's identity, configuration, lifecycle, readiness, progress, failures and
  diagnostics. See its derived values apart from the values you supplied, before deploying too.
- Add upstream models through one generic OpenAI-compatible template, beside local deployments.
- Add a model a friend's Dotcore site shares with you, from the share string they send, and see its
  state on their site ([adding a friend's model](#adding-a-friends-model)).

## Architecture

```mermaid
flowchart TB
  API["Management API"] -->|"lifecycle requests"| IC["Inference controller"]
  SCH["Model scheduler"] -->|"pause, resume"| IC
  CAT["Catalog"] -->|"declarations"| IC
  INV["Reconciled inventory"] -->|"observed facts"| IC
  EIR["Engine integration registry"] -->|"engine adapters"| IC
  IC -->|"sizing estimates"| CAP["Capacity component"]
  CAP -->|"verdicts, previews"| IC
  IC -->|"records"| SS["Site store"]
  IC -->|"snapshot in node view"| NODE["Hosting node: node-local reconciliation"]
  NODE -->|"status, readiness, attributed memory"| IC
  NODE -->|"launch lines from the hosting node"| OBS["Observability"]
  IC -->|"serving targets"| RTR["Route manager and inference router"]
  IC -->|"upstream verification"| UP["Upstream endpoint"]
```

- The inference controller owns model deployments, from intent to serving eligibility.
- The model scheduler asks it to pause idle deployments or swap group members that make room, and
  resume sleeping ones ([scheduling](scheduling.md)).
- The capacity component judges whether a configuration fits and previews its memory use
  ([machines](machines.md)).
- The hosting node runs a deployment and reports its status, readiness, attributed memory and
  whether its workload process exists ([sites](sites.md), [runtime](runtime.md)).
- The controller publishes serving eligibility to the route manager and serving targets to the
  inference router ([inference](inference.md)).

### Resolving a deployment

```mermaid
flowchart TB
  REQ["Create request"] --> SEL["Select profile configuration, engine artifact and hardware class: most specific match"]
  CAT["Catalog"] --> SEL
  FACTS["Target platform, runtime binding, observed facts"] --> SEL
  SEL --> MERGE
  subgraph MERGE["Each of the configuration's engine parameters: first value that applies"]
    S1["Supplied value"] --> S2["Profile default"] --> FG["Full GPU request limit from configuration"] --> S3["Engine release default"]
    S3 --> S4["Sizing derivation"] --> S5["Generated secret"]
  end
  MERGE --> SNAP["Deployment snapshot: values, derived values, estimates"]
```

The controller resolves a create request against the catalog and the target's observed facts, then
keeps the result as the deployment's snapshot.

- Each configuration runs the release its engine line resolves: its pin, else the line's default.
  A request may pick another live release of the line the model fits, another configuration's pin
  included ([catalog](catalog.md#capabilities)); any other is rejected saying why (the model doesn't
  fit it, it is retired, it is on another line or not in the catalog) and naming the ones it can
  run.
  Naming the release it resolves to is no pick. Profile defaults and engine parameter defaults
  then come from the picked release.
- It picks one of the profile's configurations for the target. The candidates hold the requested
  binding and have an engine artifact of their release matching the target's platform, of a kind
  its runtime binding can realize. Among them, the one supporting the most specific matching
  hardware class wins. With no candidate, the failure says which configurations lack the binding and why the
  others' artifacts don't match.
- It selects the engine artifact and the hardware class by matching their selectors against the
  target's concrete platform and observed facts. The most specific match wins.
- It selects only engine artifacts of a kind the target's runtime binding can realize, and only
  hardware classes the picked configuration supports.
- A local request that omits its engine configuration takes the selected profile's default binding.
- Values merge per engine parameter of the configuration: the supplied value, then the profile
  default, then the configuration's full GPU context per request default where applicable, then
  the engine release default, then the sizing derivation, then, for a secret, a
  generated value. A supplied value for a parameter the configuration excludes is rejected like an
  unknown one.
- A secret engine parameter has no catalog default, and sizing never reads it. Only creation
  generates a missing one, after sizing. Previews, estimates and placement need no secret value,
  so a preview carries none.
- By context, an omitted total context becomes the derived total, from the engine release's context
  behavior: room for every parallel request to use its full context per request at once, unless the
  engine adapter caps it where the engine can't use more. An omitted context per request becomes the
  engine release's default, or, with a total context given, the most one request can take from it
  under that behavior, at most the maximum context. Both are kept as derived values. The derived
  total ignores free memory: a client that wants a total context that fits proposes the capacity
  component's starting value ([machines](machines.md#capacity-component)) and supplies it.
- Launch checks take the release's context behavior as input and need no target. They accept a
  context per request from the context floor up to the smallest of the maximum context, the
  engine's maximum and the total context. A total context above the derived total is accepted
  unless the behavior rejects it. Engine adapters may add their engine's own launch limits.
- A launch rejection names the parameter, the reason and the values, so every client formats and
  places it the same way. Fit and overcommitted are advice and never reject a launch
  ([machines](machines.md#invariants)).
- It evaluates the declared sizing for the configuration, the selected hardware class and the
  binding, deriving the values the caller omitted and advisory estimates. Supplied values win.
- By context on a binding that is not sized works only where every launch value resolves without
  sizing. An engine whose cache or expert budget comes from sizing rejects it, and so does oMLX,
  whose memory limit comes from sizing by context and from the whole-pool claim in full GPU. The
  rejection points to full GPU. Derived values aren't verified hardware fit.
- Expert launch arguments don't stop derived launch values from applying. Their fit is your risk.
- Dotcore doesn't restrict what expert launch arguments ask of the engine, which runs with its own
  authority on its machine. The console and `dotc` warn where you set them that this is your risk,
  and only someone who manages the site can set them.

### Memory modes

- A deployment runs in one memory mode, set at creation:
  - **By context**: you set context per request, parallel requests and optionally the total context,
    and the engine gets exact context settings. Sizing, when declared, supplies the estimate.
  - **Full GPU**: you set parallel requests, and optionally context per request. The engine sizes
    itself against the memory it is given, and the total context is its answer.
- A request that names no mode and sets a total context asks for by context, since only by context
  takes a total; where by context isn't offered it is rejected with that reason. One that sets no
  total gets a mode the target offers: by context where the binding is sized on the release the
  deployment runs ([catalog](catalog.md#sizing)), else full GPU, else by context. So a picked
  release it isn't sized on gets full GPU where offered, and by context stays offered. The mode is
  always kept in the snapshot.
- Full GPU never keeps a total context, runs no sizing derivation, and rejects a value for a
  parameter only sizing supplies. Where the engine can pick each request's context itself, an
  empty context per request stays empty: the engine decides.
- Where the engine can't choose context per request in full GPU mode, Dotcore keeps the value
  you set. Otherwise it uses the configuration's full GPU default for context per request.
  Without one, it uses the engine release default capped at the maximum context.
- Basalt's Mistral 5 packs default to full GPU even when sized. By context requires sizing on
  the exact release. Both modes set and verify context per request and parallel requests. Neither
  accepts or reports a total context. Requests share memory as they grow, without a guarantee
  they can all reach their limits together. Warn about contention, not numeric overcommit.
- In full GPU, other Basalt expert packs grow a shared context pool into the memory left after the
  expert cache and report its capacity. A dense pack with one parallel request also grows its pool;
  its started total is that request's context. With more parallel requests, a dense pack holds
  enough of its shared pool for each serving slot's full context before it starts.
- Other Basalt packs running by context hold each parallel request's whole context from the start.
  The total context is the derived total, and any other value is rejected.
- In full GPU a set context per request caps each request where the engine can cap it while sizing
  its own pool. llama.cpp can't: there it is a floor the pool holds, and no request is capped. A
  hard cap on llama.cpp runs by context.
- In full GPU llama.cpp grows its shared pool at most to the model's maximum context, so with
  several parallel requests it starts overcommitted.
- Full GPU claims the whole pool ([machines](machines.md#occupancy)). On unified memory with free
  memory unknown, it is rejected with that reason. Creating it where other workloads hold all the
  free memory, so the claim is empty, is refused for lack of free GPU memory, and nothing is
  created. Creating it beside another workload whose claim is of unknown size is refused naming that
  workload. Previews and fits still answer for that target.
- An engine whose context is one fixed share per parallel request keeps the total its context
  behavior derives from a context per request that is set. That is arithmetic, not a memory input.
- Mode rejections are resolution errors that name the parameter or the reason. They are not launch
  rejections, which check engine parameter values against a limit.
- Resource estimates on a target answer which modes the configuration offers there, why each other
  mode isn't offered, and the one a request naming none gets, so clients offer modes from that
  answer and hold no mode rule. Full GPU is offered where the target's memory reading gives a
  whole-pool claim, which the answer carries with the parameters a request may not set in full
  GPU. By context is offered where the binding is sized, or where the engine launches by context
  without sizing.

### Admitting a deployment

```mermaid
flowchart LR
  RES["Resolved launch"] --> ADM["Admission"]
  OBS["Current observations"] -->|"memory architecture, hardware class match"| ADM
  ADM -->|"target constraints met"| OK["Accepted"]
  ADM -->|"incompatible target"| NO["Rejected before acceptance"]
  FIT["Fit verdict"] -.->|"never blocks"| ADM
```

- Admission enforces target constraints, such as a target's GPUs numbering exactly the devices the
  resolved launch uses, so an incompatible target is rejected before acceptance, not discovered at
  realization.
- Admission rechecks the retained memory architecture and hardware class match against current
  observations.
- Admission never blocks on fit ([machines](machines.md#invariants)).

### Running a local deployment

```mermaid
sequenceDiagram
  participant IC as Inference controller
  participant EA as Engine adapter
  participant N as Hosting node
  participant RT as Runtime
  participant OBS as Observability
  IC->>EA: Validate snapshot
  IC->>N: Snapshot in node view
  N->>N: Pin launch identity once
  N->>RT: Realize the launch plan
  N->>OBS: Launch line per engine start
  N->>IC: Status, pinned identity
```

- The hosting node realizes the deployment through node-local reconciliation on its runtime
  ([runtime](runtime.md)).
- The controller validates the retained snapshot through the selected engine adapter and reconciles
  the retained launch plan, with no catalog lookup or product-configuration translation.
- The hosting node pins the deployment's launch identity ([storage](storage.md#launch-identity)).
- An engine that stops on its own restarts or fails the deployment by the crash rule
  ([runtime](runtime.md#handling-a-workload-that-stops)).
- Once the engine answers ready, the controller reads the context it started with, through the
  engine adapter, once per start. The adapter returns only what the engine reports, in tokens: it
  may convert the engine's own unit or apply a measured correction of its own. The rest comes from
  the release's context behavior, so no adapter holds a context rule.
  - A context per request that is set fails the deployment, never retried or served, when the engine
    started below it or with a total below it. An empty one never fails: the engine's value is the
    deployment's.
  - A read an engine needs for correctness keeps the deployment loading and is read again. Any other
    failed read is logged, and the deployment serves without a started context.
  - The deployment read shows the started context and whether it is overcommitted, with its
    consequence, from the release's context behavior. By context, it also advises when the engine
    holds less than the resolved total. Neither fails a deployment.
  - A restart reads again: the started context isn't pinned.
- Any other readiness error is retried while the deployment keeps starting.
- A failed deployment stays failed, with its diagnostics, until you act, also when the model
  scheduler resumed it. Nothing pauses or resumes it again on its own.
- The hosting node reports each local engine start and its memory use to observability
  ([telemetry](telemetry.md#recording-an-engine-start)).

### Running an upstream deployment

```mermaid
flowchart LR
  subgraph SM["Site manager process"]
    UD["Upstream deployment reconciliation"] --> VB["Private verification boundary"]
  end
  VB -->|"verification"| UP["Upstream endpoint"]
```

- Upstream deployments reconcile in the site manager process through a separate private
  verification boundary, outside runtime and any node's realization.
- Running in the site manager process never turns an upstream endpoint into a local workload.
  Endpoint failure affects that deployment only, never healthy local targets.
- An upstream endpoint is a base URL, or another Dotcore site's tailcat address for a friend's
  model. Both use the same deployment template and verify the model before publishing readiness.

### Adding a friend's model

```mermaid
sequenceDiagram
  actor OP as You
  participant IC as Inference controller
  participant SHE as Sharing site's share entry point
  OP->>IC: Share string, route name
  IC->>SHE: Model discovery with the share token, over tailcat
  SHE->>IC: The shared model and its state
  IC->>IC: Save the upstream deployment
  loop Every health check
    IC->>SHE: Model discovery with the share token
    SHE->>IC: State, context per request, image input
  end
```

A friend's model is an upstream deployment added from a model share's string
([access](access.md#sharing-a-model)). Its endpoint is the sharing site's tailcat address and its
credential is the share token.

- Adding one reads the share string, checks with the share token that the share works, then saves
  the deployment under a route name you pick. By default the route is named after the shared name,
  with a suffix when a route already has that name. A share that doesn't work saves nothing.
- A share the site already added is reported with its route, or as its deployment when no route
  serves it, and never added twice, so running the same add again is safe; the route name that
  add asks for is ignored. A name you pick that is taken fails.
- It is external, and its trust domain is the sharing site.
- Its state on the sharing site (ready, sleeping, starting or unavailable), its context per request
  and whether it takes image input are observed on every health check, never copied when you add
  it, so later changes on the sharing site reach you without ending requests in flight. They are
  the sharing site's claims, never trusted as configuration.
- Its readiness says why it isn't ready: still connecting, the sharing site is offline, the two
  sites' Dotcore versions can't share, or the share was revoked. A revoked share withdraws readiness
  at the next health check and stays revoked. A version mismatch clears at the first health check
  after the older side updates.
- The share string, address included, is a credential. It is never logged, shown or put in
  diagnostics or errors.
- The receiving site keeps one tunnel per sharing site, however many of its models it adds.
- When the router asks for an early check of an unreachable friend's model, the receiving model
  owner shares one check per deployment and configuration, including scheduled checks. An early
  check may wake the existing tunnel's connection loop. A busy sharing site's retry delay still
  applies.
- The model owner publishes readiness only after model discovery confirms it, not when the tunnel
  connects. The check belongs to the deployment's current configuration and may finish even if
  the request that asked for it leaves. Revoked shares stay revoked.

### Advisory reads

```mermaid
flowchart LR
  INV["Reconciled inventory"] --> RES["Same resolution as admission"]
  CAT["Catalog profiles"] --> RES
  SCN["Sizing scenario"] --> RES
  RES -->|"estimates per hardware class"| COMP["Compatibility read"]
  CAP["Capacity component"] -->|"fits on free and total memory, largest fits, starting context values"| COMP
  CAP -->|"placement preview, memory parameter fits"| EST["Resource estimates"]
  CAP -->|"verdicts"| RECS["Recommendations"]
  RES --> RECS
  CAT -->|"sizing status, declared lists"| SUP["Catalog support read"]
```

- The compatibility read covers catalog model profiles and configured model targets. It runs the same
  resolution as admission over the reconciled inventory. A target without fresh observations is
  unknown.
- It names the profile configuration picked on each target, even when the profile then can't run
  there, and none when no configuration matches. The console shows that configuration's
  parameters.
- It can evaluate a sizing scenario (context per request, parallel requests and an optional total
  context) and report estimates per configuration and hardware class and the capacity component's
  two fits per target: on free memory and on total memory. Declared memory minimums always compare
  with the total.
- For each profile, before any target, it reports the scenario's derived total and the total
  context's bound from the model and engine alone, so a client sizing one scenario across profiles
  holds no context rule.
- For each running target, it reports the capacity component's largest fitting total context, the
  context per request every one of the scenario's parallel requests can use at once, and the
  starting context values with whether they're overcommitted. Narrowing by scenario uses the fit.
- A profile not sized on a target still runs there. With no estimate, its two fits compare its
  declared memory minimum with the total and free memory, or are unknown without one, and it gets no
  largest fits or starting context values.
- Estimates and the compatibility read carry each hardware class's sizing level, or not sized, on
  the engine release they are for ([catalog](catalog.md#sizing)). A class no sizing covers is
  listed without estimates.
- The catalog support read answers from the catalog alone, with no site state. It gives one row per
  profile on each hardware class its configurations support: the configuration and default binding
  it runs there, the release it runs, the binding's sizing status and next sizing step in work
  order ([catalog](catalog.md#sizing)), the recommendation entries that reach it and its related
  classes. It also gives the declared recommendation lists, each entry with the rows of its profile
  it resolves to ([recommendations](recommendations.md#declaring-the-lists)), and each live engine
  release, newest first, with the profiles on a hardware class that run it and each one's sizing
  status. The console and the CLI draw it and hold no status, relation or ordering rule.
- Resource estimates list, on each hardware class, the releases the configuration can run, newest
  upstream date first and ties by release ID, each with its version, its upstream date and its
  sizing status there, and the one it resolves to wherever it sits.
  The compatibility read gives each profile's resolved release, so clients compute no release
  rule.
- Resource estimates for a launch configuration carry the capacity component's placement preview for
  the selected target, the largest fit of each engine memory parameter there, and each context
  field's bound with its reason, the derived total and whether the values are overcommitted
  ([machines](machines.md#capacity-component)). In full GPU the engine decides the total context,
  so it has no bound, and only an engine that splits it into request shares derives one. The
  whole-pool claim doesn't follow the context values, so full GPU and a not-sized configuration
  get no largest context fits. These fits use the configuration's values as given, so they follow
  the values an operator picks; the per-target read above stays on the profile's defaults, to
  compare profiles and to start the context values. With custom arguments, the preview carries no
  demand and the estimate no fits.
- Recommendations rank the catalog's lists with the same resolution and the capacity component's
  verdicts ([recommendations](recommendations.md#ranking-models-for-a-site)).

## Resources

### Model deployment

- Every local deployment keeps an exact placement naming one node and one execution target owned by
  that node. Workload controllers reject mismatched pairs instead of choosing or correcting
  placement on the hosting node.

### Deployment snapshot

What a deployment keeps from resolution. Later catalog edits, removals or new artifact alternatives
never redefine it.

- Normalized option values.
- The exact artifact binding selected within the configuration, and the selected immutable artifacts
  and their concrete platforms. A restart keeps both the binding and artifacts, even when another
  binding uses the same artifacts.
- The selected hardware class and its resolved selector.
- Concrete engine state and capabilities.
- The configuration's thinking declaration, which the hosting node's binding reads
  ([inference](inference.md#choosing-a-thinking-effort)).
- The portable launch plan.
- The resolved memory mode.
- The engine release and its version, recorded at creation and never worked out again from the
  catalog.
- Which catalog declared the model (master, a site's additions or a development catalog) and the
  revision of the master catalog build that resolved it, when known. The manager records both at
  resolution; every node reads them from the snapshot.
- The engine-neutral sizing result: the estimates when sizing is declared, and whether the
  accelerator claim is the whole pool and stays claimed while running. Which engine parameter values
  were derived rather than supplied. The sizing status at creation.
- The engine parameter values and the selected profile's engine parameter defaults and visibility
  overrides, so clients read every value and its origin from the deployment alone.
- The definitions of the configuration's engine parameters, from the release's schema: possibly a
  subset of it. Its parameter groups travel with it.
- The selected target's memory architecture. Engine adapters derive launch settings from it.
  Non-blocking advisories, such as a host cache that adds no room on a unified target, come from it
  and the retained declarations. The one engine-specific input is adapter glue for what no
  declaration covers: llama.cpp's check for custom arguments that keep the KV cache in host memory.
- The selected target's device memory total, or its host memory total on unified targets. Engine
  adapters derive launch settings from it, never treat it as reserved capacity, and engines that
  need it reject targets without one.

### Portable launch plan

- References the engine executable, artifacts and service endpoints symbolically, never as
  runtime-specific paths, mounts or ports. The runtime resolves them ([runtime](runtime.md)).
- Keeps custom arguments and copies of credential values in the deployment's private inputs.
  The plan refers to those inputs so the hosting node can reproduce the exact argument order
  and values without consulting the catalog.

### Upstream deployment

- Keeps a template snapshot and an endpoint configuration, a base URL or a tailcat address, whose
  credentials stay private. It never keeps the local port a tunnel uses.
- A saved credential goes only to the endpoint it was saved for. Changing the endpoint's scheme,
  host or port needs the credential again; a change of path alone keeps it.
- A credential change invalidates prior health checks, revocations and serving decisions for
  that endpoint. Renaming the deployment or changing unrelated site secrets does not.
- Has no local model artifact, engine, runtime workload or exact placement. Dotcore never invents
  local hardware, engine or placement data for it.
- Local and upstream are the only kinds of serving source.

## Components

### Inference controller

#### Responsibilities

- Own model deployment intent, source-specific configuration, lifecycle, placement where it applies,
  reconciliation, readiness, status and serving eligibility.
- Own model option resolution, compatible artifact selection from each configuration's release,
  concrete engine state, accepted snapshots and portable launch plans.
- Run the compatibility read, resource estimates and recommendations.
- Project each deployment's GPU memory, as attributed by the hosting node, from that node's current
  status at read time.
- Publish serving eligibility and capabilities to the route manager, and serving targets to the
  inference router.

#### Boundaries

- Stays off the live request path.
- Never keeps a provider-specific directory or discovers provider models automatically. Upstream
  models come only from the generic OpenAI-compatible template.

#### Interfaces

- Receive: create, pause, resume and teardown requests through the management API, and pause and
  resume requests from the model scheduler ([scheduling](scheduling.md)).
- Receive: engine adapters from the engine integration registry, for engine-specific validation,
  realization and local engine transport ([runtime](runtime.md#engine-integration-registry)).
- Receive: typed status, readiness and attributed memory from hosting nodes.
- Provide: serving targets with deployment identity and capabilities to the route manager and the
  router ([inference](inference.md)).
- Provide: derived values and estimates to clients, never catalog sizing declarations.

#### State

- Deployment records and their snapshots, in the site store through its own repository.

## Invariants

- A deployment's memory reads from its hosting node's current status, never from retained state.
  Without current status or attribution, it reads as unavailable
  ([machines](machines.md#attributing-memory-to-deployments)).
- The retained memory total is fixed at creation. Deployments pick up changed hardware only when
  recreated.

## Future direction

- Safe model releases: evaluation comparison, provenance, canary rollout, explicit promotion, and
  rollback with retained capacity.
- Reviewable and exportable release evidence, and governance audit.
- Engine-local request scheduling, prefix-cache reuse and concurrent multi-user serving, qualified on
  representative models and hardware.

## Open decisions

- Release thresholds, exceptions and rollback retention.

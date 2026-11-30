# Models

A model deployment is one deployed model: a local workload on one target, or an upstream endpoint.
The inference controller owns model deployments, from intent to serving eligibility.

Code: `backend/core/src/model/` (inference controller, resolution, engine adapters),
`backend/core/src/telemetry/` (workload resource records). Model recommendations are on the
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
  NODE -->|"resource telemetry from the hosting node"| OBS["Observability"]
  IC -->|"eligible targets"| RTR["Route manager and inference router"]
  IC -->|"upstream verification"| UP["Upstream endpoint"]
```

- The inference controller owns model deployments, from intent to serving eligibility.
- The model scheduler asks it to pause idle deployments and resume sleeping ones
  ([scheduling](scheduling.md)).
- The capacity component judges whether a configuration fits and previews its memory use
  ([machines](machines.md)).
- The hosting node runs a deployment and reports its status, readiness and attributed memory
  ([sites](sites.md), [runtime](runtime.md)).
- The controller publishes serving eligibility to the route manager and eligible targets to the
  inference router ([inference](inference.md)).

### Resolving a deployment

```mermaid
flowchart TB
  REQ["Create request"] --> SEL["Select profile configuration, engine artifact and hardware class: most specific match"]
  CAT["Catalog"] --> SEL
  FACTS["Target platform, runtime binding, observed facts"] --> SEL
  SEL --> MERGE
  subgraph MERGE["Each of the configuration's engine parameters: first value that applies"]
    S1["Supplied value"] --> S2["Profile default"] --> S3["Engine release default"]
    S3 --> S4["Sizing derivation"] --> S5["Generated secret"]
  end
  MERGE --> SNAP["Deployment snapshot: values, derived values, estimates"]
```

The controller resolves a create request against the catalog and the target's observed facts, then
keeps the result as the deployment's snapshot.

- It picks one of the profile's configurations for the target. The candidates hold the requested
  binding and have an engine artifact matching the target's platform, of a kind its runtime
  binding can realize. Among them, the one supporting the most specific matching hardware class
  wins. With no candidate, the failure says which configurations lack the binding and why the
  others' artifacts don't match.
- It selects the engine artifact and the hardware class by matching their selectors against the
  target's concrete platform and observed facts. The most specific match wins.
- It selects only engine artifacts of a kind the target's runtime binding can realize, and only
  hardware classes the picked configuration supports.
- A local request that omits its engine configuration takes the selected profile's default binding.
- Values merge per engine parameter of the configuration: the supplied value, then the profile
  default, then the engine release default, then the sizing derivation, then, for a secret, a
  generated value. A supplied value for a parameter the configuration excludes is rejected like an
  unknown one.
- A secret engine parameter has no catalog default, and sizing never reads it. Only creation
  generates a missing one, after sizing. Previews, estimates and placement need no secret value,
  so a preview carries none.
- An omitted total context becomes the derived total, from the engine release's context behavior:
  room for every parallel request to use its full context per request at once, unless the engine
  adapter caps it where the engine can't use more. An omitted context per request becomes the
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
- Engines that need sizing deploy only when the catalog declares it. Derived values aren't verified
  hardware fit.
- Expert launch arguments don't stop derived launch values from applying. Their fit is your risk.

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
  N->>IC: Status, pinned identity
  IC->>OBS: Resource telemetry
```

- The hosting node realizes the deployment through node-local reconciliation on its runtime
  ([runtime](runtime.md)).
- The controller validates the retained snapshot through the selected engine adapter and reconciles
  the retained launch plan, with no catalog lookup or product-configuration translation.
- The hosting node pins the deployment's launch identity ([storage](storage.md#launch-identity)).
- An engine that stops on its own restarts or fails the deployment by the crash rule
  ([runtime](runtime.md#handling-a-workload-that-stops)).
- A deployment whose engine starts with less than its resolved context per request fails instead of
  serving it; it is never retried or served. Any other readiness error is retried while the
  deployment keeps starting.
- A failed deployment stays failed, with its diagnostics, until you act, also when the model
  scheduler resumed it. Nothing pauses or resumes it again on its own.
- The inference controller records workload resource telemetry on the hosting node for its ready
  local deployments ([storage](storage.md#workload-resource-records)).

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
- For each running target, it reports the capacity component's largest fitting total context, the
  context per request every one of the scenario's parallel requests can use at once, and the
  starting context values with whether they're overcommitted. Narrowing by scenario uses the fit.
- Resource estimates for a launch configuration carry the capacity component's placement preview for
  the selected target, the largest fit of each engine memory parameter there, and each context
  field's bound with its reason, the derived total and whether the values are overcommitted
  ([machines](machines.md#capacity-component)). These fits use the configuration's values as
  given, so they follow the values an operator picks; the per-target read above stays on the
  profile's defaults, to compare profiles and to start the context values. With custom arguments,
  the preview carries no demand and the estimate no fits.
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
- The selected immutable artifacts and their concrete platforms.
- The selected hardware class and its resolved selector.
- Concrete engine state and capabilities.
- The portable launch plan.
- The engine-neutral sizing result when sizing is declared, and which engine parameter values were
  derived rather than supplied.
- The engine parameter values and the selected profile's engine parameter defaults and visibility
  overrides, so clients read every value and its origin from the deployment alone.
- The definitions of the configuration's engine parameters, under the release's schema identity:
  possibly a subset of that schema. Its parameter groups travel with it.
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

### Upstream deployment

- Keeps a template snapshot and an endpoint configuration whose credentials stay private.
- Has no local model artifact, engine, runtime workload or exact placement. Dotcore never invents
  local hardware, engine or placement data for it.
- Local and upstream are the only kinds of serving source.

## Components

### Inference controller

#### Responsibilities

- Own model deployment intent, source-specific configuration, lifecycle, placement where it applies,
  reconciliation, readiness, status and serving eligibility.
- Own model option resolution, compatible artifact selection from each configuration's approved set,
  concrete engine state, accepted snapshots and portable launch plans.
- Run the compatibility read, resource estimates and recommendations.
- Project each deployment's GPU memory, as attributed by the hosting node, from that node's current
  status at read time.
- Publish serving eligibility and capabilities to the route manager, and eligible targets to the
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
- Provide: eligible targets with deployment identity and capabilities to the route manager and the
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

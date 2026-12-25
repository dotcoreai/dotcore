# Runtime

The runtime starts, watches and stops workloads on one machine: model engines and app services. It
runs them as Docker containers, native host processes or simulations. The runtime backends and the
engine integration registry own it.

Code: `backend/runtime/` (owner-neutral contracts), `backend/runtime_backends/`,
`backend/launcher/`, the engine integration in `backend/core/src/model/engine/`.

## Capabilities

- Run models and apps on Linux with Docker and NVIDIA GPUs.
- Run models as native llama.cpp or oMLX processes on a Mac, and apps in Docker Desktop.
- Restart the Dotcore server without stopping native workloads.
- Run a development site on a declared machine, without its hardware, and see memory and fit
  behave as on the real machine.

## Architecture

```mermaid
flowchart TB
  subgraph Node["Hosting node"]
    CTRL["Controllers' node-local reconciliation"]
    EIR["Engine integration registry"]
    RB["Runtime backend: Docker, native or simulated"]
    AM["Artifact manager"]
    W["Workloads"]
  end
  RTR["Inference router"]
  CTRL -->|"workload intent, expected memory"| RB
  RB -->|"realization identity, endpoints, bindings, observations"| CTRL
  RB -->|"starts, stops, storage attachments"| W
  AM -->|"prepared artifacts"| W
  CTRL -->|"launch translation, readiness"| EIR
  RTR -->|"in process or authenticated peer call"| EIR
  EIR -->|"probes, invocations"| W
```

- Runtime backends realize workloads on their own machine.
- The engine integration registry turns a realized workload into readiness checks and inference
  bindings.
- Workloads are the engines and app services that run.

### Realizing a workload

```mermaid
flowchart TB
  C["Controller's node-local reconciliation"] -->|"workload intent"| RB["Runtime backend"]
  C -->|"physical artifact preparation"| AM["Artifact manager"]
  AM -->|"verified artifacts"| W["Workload"]
  RB -->|"checks, realizes"| W
  RB -->|"realization identity, endpoints, bindings"| C
  RB -->|"unsupported: rejected, no fallback"| C
  W -.->|"failure changes observations only"| C
```

The controllers decide what should run. On each hosting node, their node-local reconciliation hands
the runtime backend a workload intent: what to launch, with which artifacts, devices and storage.
The backend realizes it and reports back what it started and where it listens.

- The runtime materializes owner-neutral workload intent for its target, including resolving its
  symbolic executable, artifact and service references. It never interprets catalog entries or
  engine options.
- The backend checks the destination against the workload's retained constraints, including platform
  and artifact kind, before launching.
- Physical artifact preparation belongs to the artifact manager ([storage](storage.md)). The runtime
  owns virtualized startup. Controllers keep the operation's progress, failure and cancellation.
- An image that fails to build or doesn't match its pinned identity fails its deployment, with the
  build output when there is some. It isn't prepared again until the deployment starts afresh.
- Runtime failure changes observations, never desired intent.

### Handling a workload that stops

```mermaid
flowchart TB
  S["Workload found stopped, or its engine confirmed stopped"] --> RAN{"Did this node run it in the generation?"}
  RAN -->|"no"| START["Start it as usual"]
  RAN -->|"yes"| READY{"Was the deployment ready in the generation?"}
  READY -->|"no"| FAIL["Deployment fails, workload stays stopped"]
  READY -->|"yes"| BUDGET{"Crash budget spent within the window?"}
  BUDGET -->|"no"| RESTART["Restart it in the same generation"]
  BUDGET -->|"yes"| FAIL
```

An engine or app service can stop on its own. The runtime backend reports the stop with the
workload's exit status, and the hosting node's reconciliation decides what the stop means for the
deployment. The same rule holds for model and app deployments.

- The rule counts within one lifecycle generation of the deployment. Deploying, resuming and
  redeploying each start a new one, with nothing counted.
- A workload that stops before its deployment was ready in the generation fails the deployment at
  once, with no restart.
- A workload that stops after its deployment was ready restarts. Once it has stopped a set number
  of times within a set time window, the deployment fails instead. Restarts stay in the same
  generation, so a crash while a restart is still loading counts against the same budget.
- A stopped workload that this node didn't run in the generation isn't a crash, such as after a
  runtime or host restart, even while the deployment was loading. It starts as usual. Only a
  deployment recorded as ready counts as ready in the generation; the recorded lifecycle state
  stands in for what the node no longer remembers.
- An engine whose service can outlive it reports the stop while its workload keeps running. Once
  it has reported so without interruption for a set confirmation time, the node stops the workload
  and this rule applies, with no exit status. A shorter report, as a service can give while its
  engine starts, changes nothing, and the deployment shows loading.
- The failure carries the exit status, or says the runtime reported none or that the engine
  reported the stop, and the workload's last output, with secret values masked. It reaches the
  site manager from remote nodes too.
- A failed deployment stays stopped. Pausing and resuming it, or deploying it again, retries it.

### Serving through a workload

```mermaid
flowchart TB
  CTRL["Controller"] -->|"is it ready?"| EIR["Engine integration registry"]
  RTR["Inference router"] -->|"same process"| EIR
  RTR -->|"other node"| PEER["Node's authenticated peer endpoint"]
  PEER --> EIR
  EIR -->|"readiness probes, invocations"| W["Workload"]
```

The controller asks the registry whether a workload is ready, and the router asks it to invoke the
workload's binding ([inference](inference.md#serving-a-request)).

- Inference requests and readiness probes never go through the runtime backend.

## Resources

### Realization

One realized workload on one backend.

- Its realization identity includes every isolation-sensitive part of the intent, so a changed
  isolation requirement never reuses an incompatible workload.
- It keeps running across server restarts and is rediscovered from ownership evidence, unless its
  runtime binding ties its lifetime to the server process. Rediscovery fails closed.

### Storage attachment

Node-local storage a workload asks for.

- Its kind is a recreatable cache or app data. Its namespace and key are chosen by the owner.
- Owners mark storage shared beyond one deployment as expiring when unused. The runtime records when
  such storage was last used.

### Workload cache

Recreatable workload scratch, kept per site on each machine and keyed by its owner: one deployment,
or one engine artifact.

- It isn't a product artifact, inventory or desired state.
- Site reset and deletion remove the site's caches on the machine they run on. Shared workload storage
  falls under [machine cleanup](storage.md#machine-cleanup).

### Native workload state

The state and logs of native workloads, kept in the site's folder, apart from the node store. Not
product state.

- Ownership evidence names the site, the node and the canonical state location, so removing native
  workloads never needs the site's identifier.

## Components

### Runtime backends

Each backend realizes workloads for one kind of target:

- Docker runs workloads as containers on Linux targets. On a Mac, Dotcore reaches Docker Desktop.
  Its linux/arm64 target reports no GPU, so GPU apps run on the CPU there. Engine containers share
  one network per site and execution target, where no container can reach another, and no container
  on another network can reach them.
- Native runs each workload as a host process on the host platform, darwin/arm64 included, held by a
  launcher process per workload.
- Simulated runs workloads on the node's declared machine. Each running model workload uses its resolved
  estimate of that machine's memory, except a not-sized deployment by context and every full GPU
  deployment. Their claim is the whole pool, so they use the class's declared memory minimum, at
  most the claim, or half the claim without one, and observations stay within the machine's total.
  Each model reports a started context: the total is, in full GPU, its claim at a fixed size per
  token, by context the resolved total; the context per request is the one the launch sets. Each running app unit uses a fixed synthetic share of its host memory and CPU
  time, so observations, capacity and fit move as on the real machine. Its targets name the declared
  GPUs and pass the same checks as real targets. It never downloads engine artifacts.

#### Responsibilities

- Realize workload intent on infrastructure local to their hosting process.
- Publish each workload's primary endpoint on the host port its owner asks for.
- Publish an engine only on its machine's loopback address, where the router calls it. Engines ask
  for no key, so programs running on that machine can still call them directly.
- Report an engine container found on any other network as unusable, and never start or serve it. Its
  controller replaces it.
- Resolve site host names for their workloads and pin them as host entries.
- Provision the storage attachments the intent asks for, by kind, namespace and key.
- Advertise which optional, isolation-affecting realization features they support.
- Rediscover their workloads after a restart from ownership evidence.

#### Boundaries

- Own no product state. Don't choose placement, resolve catalog profiles, judge product readiness,
  or make reconciliation decisions. The controllers do.
- Never substitute another artifact, platform, device set or target, and never fall back silently to
  another backend.
- Don't prepare or cache product artifacts. A virtualized backend owns its own startup but claims
  neither artifact transfer nor the artifact cache.
- Never hand host paths to owners. Owners name storage, and the backend maps it.
- May expose infrastructure diagnostics, but never collect or retain telemetry.
- Controllers never select or list backends.
- An unreachable Docker daemon makes only Docker-backed app targets unavailable: their workloads
  don't start and they can't be deployed. The target stays declared with its recorded endpoint
  configuration, reports unavailable and recovers when Docker returns. Native model targets keep
  serving, even when a server starts while Docker is down, and their action fence is untouched. The outage never removes or replaces a target or blocks a node's restart.
- A runtime that launches from artifact references alone, like the simulated one, follows the
  synthetic launch identity rules in [storage](storage.md#launch-identity).
- Simulation isn't a catalog engine kind, a routing authority or a product-state owner.

#### Interfaces

- Receive: owner-neutral workload intent, which doesn't depend on who sent it.
- Receive: the workload's expected memory per GPU and in host memory. The simulated backend uses it,
  and real backends ignore it.
- Return: the exact realization identity, service bindings as opaque names, assigned endpoints, the
  target's effective platform and other infrastructure observations.
- Return: each local workload's host process identity, qualified by node, so the node can attribute
  memory. It's a passing observation, not product state or telemetry.
- Return: the point-in-time CPU time and memory use of the workload groups they own, on request,
  where the infrastructure exposes it. Otherwise "unavailable", never an estimate.
- Return: a local model workload's current host memory and measurement method on request. Include
  shared memory but exclude clean file cache. Report incomplete or missing readings as unavailable,
  never as zero. Simulated workloads report a labeled estimate. The node decides whether host
  memory applies from the machine description.
- Return: whether the workload's assets must be physically present on the host, or are virtualized.
- Reject: an explicit requirement they don't support, before creating the workload, with no silent
  fallback.

### Engine integration registry

Typed engine adapters, one per engine kind.

#### Responsibilities

- Translate launches per engine kind, leaving the size to the engine in full GPU, report the context
  the engine started with, materialize them as runtime workloads, run readiness probes, and create
  inference bindings.
- Give engine adapters a way to turn a backend's opaque service bindings into
  readiness and invocation capabilities.
- Make each binding choose a request's thinking effort from its deployment's thinking declaration,
  whatever runtime backend realized the workload, simulated ones included
  ([inference](inference.md#choosing-a-thinking-effort)).
- Give each engine adapter a writer that puts that choice in its engine's form. Most reuse one
  shared default; an adapter writes a choice its own way where its engine needs it, such as an off
  form the engine accepts. Each adapter rejects at catalog load a declaration its writer can't
  carry.

#### Boundaries

- Owns no product state.
- Works the same whichever runtime backend realized the workload.
- Engine adapters never pick a thinking level: they only write the binding's choice.

#### Interfaces

- Shared by composition between controller readiness and router invocation.

#### State

- Keeps each exact binding only in the process that hosts the realization.

### Workloads

- Inference engines are model servers that run inference, distinct from engine release declarations
  in the catalog.
- App workloads are running instances of hosted apps.
- Development tooling may run its own transient workload through the runtime. It creates no product
  state or serving eligibility, and roots no artifacts. It may run a model on a named release of the
  configuration's engine line (its default, candidate or a pinned release) instead of the one
  resolution picks, so a candidate is qualified before it becomes the default. Controlled measurement
  sessions own their launches and cleanup ([telemetry](telemetry.md#controlled-development-measurements)).

#### Responsibilities

- Inference engines serve requests for one model deployment through the bindings the engine
  integration registry creates.
- App workloads run hosted app services. They reach models at the inference base URL, through their
  linked inference route, with their deployment's own API key ([apps](apps.md)).
- GPU apps download their own checkpoints into app storage, which later deployments of the app on
  that machine reuse.
- Use only the devices, storage attachments and host port their workload intent names.

#### Boundaries

- Own no product state and don't judge their own readiness. The workload controllers do.
- Get no platform credentials, site store access, control-plane interfaces or host runtime
  privileges.
- Keep IPC isolated by default. Shared host IPC is a narrow, explicit workload requirement. It grants
  no extra devices, credentials, mounts, network exposure, privileged execution or product
  authority.
- Never rely on their container's DNS for site host names. The runtime backend pins them.
- Users never reach an app through private workload ports. They use app access ([apps](apps.md)).
- A workload's failure changes observations, never desired intent
  ([realizing a workload](#realizing-a-workload)).

## Invariants

- Any change to a workload fails closed when ownership evidence is missing, foreign, malformed or
  ambiguous. Dotcore never adopts workloads or execution targets it doesn't own.
- A reset, delete or node leave touches only workloads recorded under its own state location, and
  never another site's state. A copied site folder never adopts or changes the original's workloads.

## Future direction

- Host and workload isolation as a supported capability.

## Open decisions

- Additional runtime adapters, distributed engine profiles and the remaining isolation mechanics.
- Cache size limits and automatic reclaim of workload storage.

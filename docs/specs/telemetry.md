# Telemetry

Telemetry records what each engine start of a model deployment does: what ran and on what machine,
its memory from engine start to stop, failed starts, and each request's size and speed. Observability
keeps the records on each machine; the inference controller on the hosting node and the inference
router write them, and Dotcore's sizing tools read them. Sharing them with Dotcore is opt-in.

Code: `backend/core/src/telemetry/` (records), `backend/core/src/sizing_fit/` (sizing tools),
`proto/dotcore/telemetry/` (record format).

## Capabilities

- Keep, on each machine, a record of every engine start: what ran, the build and the machine, its
  memory from start to stop, how startup went and why the engine stopped.
- Keep the size and timing of the requests each engine start served, never their content.
- Fit and check catalog sizing from the records of any number of machines, the records alone
  answering what a sizing, engine qualification or new model needs from a launch.
- Choose at site initialization whether the site shares telemetry with Dotcore. Nothing is shared
  unless you choose to.

## Architecture

```mermaid
flowchart LR
  NODE["Hosting node: inference controller"] -->|"launch and memory lines"| REC["Observability: telemetry records"]
  DEV["Development tooling"] -->|"launch and memory lines"| REC
  R["Site manager node: inference router"] -->|"request batches"| REC
  REC -->|"record lines"| FIT["Sizing tools"]
  REC -.->|"opt-in, open decision"| UP["Dotcore telemetry service"]
```

- Observability owns the telemetry records on each machine ([storage](storage.md)).
- The inference controller on the hosting node writes a launch line per engine start of its local
  deployments, then memory lines ([models](models.md#running-a-local-deployment)).
- The inference router writes request batches for the node-hosted deployments it serves
  ([inference](inference.md)).
- Development tooling writes launch and memory lines for the transient workloads it measures, never
  request batches.
- The sizing tools read record lines from any number of machines' folders.

### Recording an engine start

```mermaid
sequenceDiagram
  participant N as Hosting node
  participant O as Observability
  participant R as Inference router
  N->>N: Engine starts, readings begin
  N->>O: Launch line, when startup ends
  loop While requests run
    R->>O: Request batch
  end
  loop Each hour since ready
    N->>O: Memory line
  end
  N->>O: Stop line
```

- One engine start is one launch. A crash restart is a new launch, with its own started context and
  ready time.
- The hosting node owns the launch key (the deployment, its lifecycle generation and the engine start
  number) and the ready time, and reports both in deployment status. The router keys and times its
  request batches from them, offset from the ready time on the node's clock, which can differ from
  the manager's by seconds. After a backend restart, the node re-derives both from its records.
  A start number is kept before status shows it and is never given out again, even when the
  backend stopped before the launch line was written. A day file that can't be read is left out;
  the others are still read.
- Status never shows a number or ready time before the node knows it, or after the engine stopped,
  crashed or was replaced: unknown stays absent, never zero.
- Readings start at engine start, so the highest memory before ready is kept. GPU and host memory
  are read together, so a total is one instant's sum.
- The launch line is written when startup ends: ready, failed or stopped. A failed start keeps its
  typed reason and figures, never log text, a crash restart's included.
- The memory free before start is read just before the engine starts. An engine found already
  running, as after a backend restart, has none.
- Memory lines cover each hour since ready, and the stop line the last partial hour with why the
  engine stopped. A backend shutdown isn't a stop. An engine that keeps running across a backend
  restart keeps its hours and loses only the open hour's readings, and those of the hours while the
  backend was down.
- An engine that ended while the backend was down gets one stop line when the backend comes back,
  saying so, with no end time. An engine another one replaced before its end was seen ends as
  unknown, never as stopped by Dotcore.
- Lines after the launch line name their launch by key. While the engine runs, its launch line is
  repeated in each day's file with the same record identity, so removing old files never orphans a
  running engine's lines.
- Request batches carry a load summary of every request and a sample of each, thinned at random past
  a budget. The summary is never thinned.
- A request an engine refused for lack of memory is told apart from other engine errors only where
  the engine says so. No refusals recorded never means memory was enough. Requests refused as the
  caller's mistake, and those that waited past the wake limit, are never engine errors.
- A development launch is a failed start only when its engine reported a refusal. An exit whose
  readiness is unknown is left out, never guessed.
- Recording is best-effort. It never slows or fails a launch or a request, and drops under pressure,
  counting what it dropped.

### Reading the records

- The sizing tools read the same lines on every machine, with no engine log and no access to the
  machine. Lines from several folders join by launch key; repeated or copied lines are one by
  record identity.
- A reading that can't show what a configuration needs is never fitted, and the tools name it with
  the reason: a simulated launch, a start that left layers off the GPU, or a full GPU start that
  stopped at the maximum context.
- The highest memory while starting is judged apart from memory once ready, since an engine can take
  warm-up memory only when it is free.
- The rise in the host's used memory counts as a launch's own only for a development measurement,
  which runs alone; a deployment's would count other workloads' memory, so it isn't recorded.
- A request batch whose launch line was removed is counted as unmatched, never an error.

## Resources

### Telemetry records

- Day files of record lines on each machine, under the site folder. Launch and memory lines are kept
  on the machine that ran the engine, request batches on the site manager node.
- Three line kinds: a launch line per engine start, memory lines, and request batches. Every line
  has its own record identity.
- A launch line holds what ran (the resolved configuration, values and memory mode, the catalog
  estimate, the whole-pool claim and the memory free before start), the Dotcore and catalog
  revisions, the machine, how memory is measured, the startup readings and outcome, and the facts
  that decide whether it may ever leave the machine.
- Host memory counts what the host can't take back, and each launch names how it was measured.
  Values are bytes and milliseconds.
- Records keep local values as they are: identities, start times and launch argument tokens with
  sensitive values masked.
- Kept for a bounded age and size per machine, oldest first.

## Components

### Observability

#### Responsibilities

- Keep the telemetry records on each machine, and their retention.
- Hold the one record format every writer and reader uses.

#### Boundaries

- Decides nothing about deployments or catalog sizing; the catalog changes only through a
  maintainer's review ([catalog](catalog.md)).
- Never sends records anywhere without the site's sharing choice.

#### Interfaces

- Receives launch and memory lines from the hosting node's inference controller and development
  tooling, and request batches from the inference router.
- Hands record lines to the sizing tools.

#### State

- The telemetry records, per machine.

## Invariants

- Nothing leaves a machine unless the site chose to share. Sharing is off by default and chosen at
  site initialization.
- Never recorded: prompt or response content, route names, callers and users, IP addresses, GPU
  serials, image references, paths, secrets, free-text values, sensitive argument values and log
  text.
- Never shared: launches of models outside the master catalog, upstream deployments, launches with
  custom arguments, simulated and development launches, names and host names, and the runtime's
  workload instance identity.
- Telemetry is never usage accounting, billing or per-user analytics.

## Future direction

- A report per engine start computed from the records over a window: memory per pool and speed by
  context size and concurrency.
- Maintainers size catalog models from many sites' telemetry: sizing constants and safety margins,
  failed starts, and expected speed per model and GPU.

## Open decisions

- What sharing sends, settled once the local records prove enough for sizing: sharing levels (a
  report, record lines), consent categories and how a changed category is asked again.
- How shared identities are protected: hashed identities, rounded times and the site secret.
- How a site's record lines from several machines reach the one that sends them.
- The receiving service: what it accepts, keeps and for how long, and changing or turning off
  sharing after site initialization.

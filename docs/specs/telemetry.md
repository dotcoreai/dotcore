# Telemetry

Telemetry records what each engine start of a model deployment does: what ran and on what machine,
its memory from engine start to stop, failed starts, and serving requests' size and speed. Observability
keeps the records on each machine; the inference controller on the hosting node and the inference
router write them, and Dotcore's sizing tools read them. Sharing them with Dotcore is opt-in.

Code: `backend/core/src/telemetry/` (records), `backend/core/src/sizing_fit/` (sizing tools),
`proto/dotcore/telemetry/` (record format).

## Capabilities

- Keep, on each machine, a record of every engine start: what ran, the build and the machine, its
  memory from start to stop, how startup went and why the engine stopped.
- Keep the size and timing of serving requests each engine start served, never their content.
- Measure a transient development launch under externally supplied scenarios, with separate startup
  and scenario memory peaks and the actual load and outcome of each scenario.
- Fit and check catalog sizing from the records of any number of machines, the records alone
  answering what a sizing, engine qualification or new model needs from a launch.
- Choose at site initialization whether the site shares telemetry with Dotcore. Nothing is shared
  unless you choose to.

## Architecture

```mermaid
flowchart LR
  NODE["Hosting node: inference controller"] -->|"launch and memory lines"| REC["Observability: telemetry records"]
  DEV["Development tooling"] -->|"development measurements"| REC
  R["Site manager node: inference router"] -->|"request batches"| REC
  REC -->|"record lines"| FIT["Sizing tools"]
  REC -.->|"opt-in, open decision"| UP["Dotcore telemetry service"]
```

- Observability owns the telemetry records on each machine ([storage](storage.md)).
- The inference controller on the hosting node writes a launch line per engine start of its local
  deployments, then memory lines ([models](models.md#running-a-local-deployment)).
- The inference router writes request batches for the node-hosted deployments it serves
  ([inference](inference.md)).
- Development tooling writes measurements for its transient workloads, never router request batches
  ([controlled development measurements](#controlled-development-measurements)).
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
- The recorder tracks when each reading was taken, which workload and memory pools it covers,
  and gaps in the sampling schedule. A reading must belong to the same engine start throughout
  acquisition. A late result cannot move a reading across readiness, a memory hour or a restart.
- While a stop Dotcore asked for finishes, an engine can give back a GPU's memory before its process
  exits. A reading then counts that GPU as zero only when it started after the runtime was asked, the
  runtime took the request, the engine's process still ran, and a complete list of the GPU's
  processes held none of the engine's and none first seen since the engine was last measured there.
  The engine must have been measured on that GPU before, and no later reading may show it there.
  - Each GPU is judged alone. A total counts such a GPU as zero only when host memory and every other
    GPU were really read in the same pass, on dedicated and unified memory alike.
  - The record keeps these readings apart from measured ones.
  - Anything else stays a missing reading: a crash, a failed or partial list, an engine gone before
    the request or seen again. An engine absent from the list never proves zero by itself.
- Startup coverage begins before the first attributable reading. A gap is closed only for pools
  and times covered by verified non-execution or a measured upper bound with known scope and
  lifetime. A complete sampling schedule does not rule out a spike between samples.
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
  The router distinguishes discarded samples from lost or unmatched attempts. Each batch keeps
  its interval, sequence and clock uncertainty where known. A router restart breaks continuity.
- A request an engine refused for lack of memory is told apart from other engine errors only where
  the engine says so. No refusals recorded never means memory was enough. Requests refused as the
  caller's mistake, and those that waited past the wake limit, are never engine errors.
- For development measurements outside a controlled session, a launch is a failed start only when
  its engine reported a refusal. An exit whose readiness is unknown is left out, never guessed.
- Recording is best-effort. It never slows or fails a launch or a request, and drops under pressure,
  counting what it dropped.

### Controlled development measurements

```mermaid
sequenceDiagram
  participant C as External caller
  participant D as Development tooling
  participant W as Transient engine workload
  participant O as Observability
  C->>D: Start controlled session
  D->>W: Launch and observe
  D->>C: Ready event with proven endpoint
  loop Each numbered scenario
    C->>D: Begin scenario
    D->>C: Scenario began
    C->>W: Scenario requests
    opt Engine progress can be verified
      C->>D: Open and close an activity interval during requests
      D->>C: Acknowledge each boundary
    end
    C->>D: Actual load and outcome summary
    D->>C: Scenario ended
  end
  D->>W: Bounded cleanup
  D->>O: Launch and scenario records
  D->>C: Session outcome
```

- One controlled session owns one measured engine launch and its bounded cleanup. Repeated launches
  are separate sessions and records, even when they reuse a cache. They create no deployment or
  serving eligibility and don't pass through the inference router.
- The session exposes an endpoint only when it has proven that endpoint belongs to its launch.
  An endpoint alone is not readiness evidence. Startup outcome and readiness remain separate facts.
- The packaged recorder identifies the catalog by the build revision only when it uses the
  bundled catalog without additions. A different catalog or a development overlay leaves the
  catalog revision unknown without erasing a known recorder revision.
- It samples memory frequently during startup and records the startup peak separately from each
  numbered scenario's peak. Scenario intervals are disjoint, so a reading belongs to at most one
  scenario. Peaks are sampled observations, not claims about unobserved instants.
- Ending a scenario fixes the cutoff for its last sample. The caller's end time stays separate.
  The recorder can wait briefly for a reading already taken, never extend the cutoff to fill a gap.
  Closing samples count toward the whole scenario's memory use, not proof of active load.
- To show simultaneous work, the caller must establish progress on the same executing requests
  across an acknowledged interval and the context held throughout it. Only readings wholly inside
  that interval qualify. Overlapping calls and queued requests do not establish engine activity.
- An external caller supplies the actual load and outcome summary for each scenario. Development
  tooling doesn't generate traffic or record request content, and the router writes no batches for
  these requests.
- Startup coverage spans launch to readiness, including time before the first attributable reading.
  Each scenario has its own coverage. Missing readings or attribution are never treated as zero use.
  A partial reading can establish a peak for the pool it measured. It cannot fill a gap in
  coverage of the whole workload. Separate host and GPU peaks never add up to a measured total.
- During controlled startup the recorder also samples whole-device use on dedicated GPUs and
  growth in host use on isolated unified hosts. These samples have their own acquisition times
  and coverage, including before process discovery. Slow attribution cannot hold up the next
  hardware read. Only readings from the same pass can overlap. Hardware acquired before readiness can
  count even if attribution finishes later. Neither series measures a process tree.
- The session attempts to clean up its own workload within a bound, including after failure or
  cancellation, and reports cleanup that isn't confirmed. After abrupt termination, the ownership
  handle supports recovery and cleanup of that exact workload without adopting or changing another.
  An incomplete session remains incomplete, never successful by inference.
- Controlled development measurements are never shared.

### Reading the records

- The sizing tools read the same lines on every machine, with no engine log and no access to the
  machine. Lines from several folders join by launch key; repeated or copied lines are one by
  record identity.
  Conflicting copies cannot establish a match. A strict comparison accounts for every expected
  launch and scenario, including missing attempts. It checks the selected artifact binding,
  builds, machine, settings, measurement method and source of each observation. Requested,
  derived and engine-reported values are distinct.
- A reading that can't show what a configuration needs is never fitted, and the tools name it with
  the reason: a simulated launch, a start that left layers off the GPU, or a full GPU start that
  stopped at the maximum context.
- A fit compares like observations from independent launches. It keeps readiness readings apart
  from measured loads. Missing build or catalog revisions cannot establish a match, and unknown
  layer placement cannot prove full GPU placement. A reading excluded from a fit can still show
  that a memory estimate was too low.
- The highest memory while starting is judged apart from memory once ready, since an engine can take
  warm-up memory only when it is free.
  A controlled startup peak with valid readings but incomplete coverage is reported only as a
  lower bound. It can show that unified memory exceeded the estimate, but cannot show that startup
  stayed within it or contribute to a fit or its margin.
- The independent hardware comparison needs every startup slot sampled on time, at least one
  overlapping workload reading, no smaller hardware reading in any such pair and no sample
  above demand. A larger hardware reading alone does not prove a workload overrun. A pass
  neither fills missing workload readings nor encloses the time between samples.
- The hours of an engine Dotcore stopped are complete when every reading due was measured, or
  recorded as finding a GPU already given back at the end of the requested stop. Such a reading is
  never a measured value and explains no other gap.
- The rise in the host's used memory counts as a launch's own only for a development measurement,
  which runs alone; a deployment's would count other workloads' memory, so it isn't recorded.
- For a controlled session, only a successful scenario whose actual load achieved the intended
  scenario, whose measurements have complete coverage, and whose launch is comparable to the sizing
  being fitted is eligible. A controlled session never falls back to legacy fitting when scenario
  evidence is absent, incomplete or ineligible. The tools report the reason it is excluded.
- A fit uses at most one eligible scenario per controlled launch. Startup, readiness and other
  scenarios are reported separately, rather than counted as independent launch fits.
  The order of records never settles an ambiguous choice. Separate peaks in context and
  concurrency do not show that a workload reached both at once.
- A request batch whose launch line was removed is counted as unmatched, never an error.
- A batch establishes completions in a memory interval only when its timing, including clock
  uncertainty, places it there. It cannot identify which request caused a peak. Missing batches
  never prove inactivity. Gaps in traffic evidence do not invalidate an independent measurement
  of memory reserved at readiness. Repeated hours are not independent launches.
- The tools judge comparability, prediction accuracy and demand including allowances separately.
  A measured overrun can disprove safety even with missing samples. An upper bound above demand
  is inconclusive. A bound is never a measured peak.
- A proposed equation stays outside the catalog. The tools compare it unchanged against training
  launches and independent launches held out of the fit. Support is limited to the settings and
  phases tested. Replaying a capacity decision uses recorded pool inputs and the same capacity
  rules as placement. Missing claims cannot establish free capacity. A projection is not an offer.

## Resources

### Telemetry records

- Day files of record lines on each machine, under the site folder. Launch and memory lines are kept
  on the machine that ran the engine, request batches on the site manager node.
- Three line kinds: a launch line per engine start, memory lines, and request batches. A controlled
  session keeps its outcome on the launch line and its scenario measurements on memory lines. Every
  line has its own record identity.
- A launch line holds what ran (the resolved configuration, values and memory mode, the catalog
  estimate, the whole-pool claim and the memory free before start), the Dotcore and catalog
  revisions, the machine, how memory is measured, the startup readings and outcome, and the facts
  that decide whether it may ever leave the machine.
  When a capacity comparison is requested, it keeps the policy and the pool inputs available
  at that decision, not a later reading of free memory.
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

- Receives launch and memory lines from the hosting node's inference controller, development
  measurements from development tooling, and request batches from the inference router.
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

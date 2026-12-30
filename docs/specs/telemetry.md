# Telemetry

Observability keeps local records of engine starts, memory use and request performance.
The sizing tools use these records to evaluate catalog estimates without access to the machine.

Code: `backend/core/src/telemetry/`, `backend/core/src/development/`, `backend/core/src/sizing_fit/`
and `proto/dotcore/telemetry/`.

## Capabilities

- Identify what ran, where it ran, how much memory it used and why it stopped or failed to start.
- Compare everyday traffic with controlled measurements without recording request content.
- Use local records to fit and check sizing, evaluate engine releases and assess new models.
  For planned experiments, use the frozen plan for intent and receipts for custody. Identify what
  the evidence cannot establish.
- Choose at site initialization whether to share telemetry with Dotcore.

## Architecture

```mermaid
flowchart LR
  N[Hosting node] -->|Launch and memory| O[Observability]
  R[Inference router] -->|Request batches| O
  D[Development tooling] -->|Controlled measurements| O
  O -->|Local records| S[Sizing tools]
```

- The [inference controller](models.md#running-a-local-deployment) observes local engines.
- The [inference router](inference.md) measures requests on the site manager.
- Development tooling measures transient workloads outside the router.
- Observability owns the record format and [local retention](storage.md#telemetry-records).
- Sizing tools compare observations with the matching catalog.

### Recording an engine start

```mermaid
sequenceDiagram
  participant N as Hosting node
  participant R as Inference router
  participant O as Observability
  N->>O: Launch and startup outcome
  opt Engine ready
    N->>R: Engine start and ready time via deployment status
    par While serving
      N->>O: Memory peaks
    and While serving requests
      R->>O: Request batches
    end
    N->>O: Final memory and stop reason
  end
```

- A launch is one engine start, identified by deployment, lifecycle generation and start number.
  The hosting node preserves the number before publishing it and never reuses it. It publishes
  only known values for the current engine. A crash restart gets a new identity and ready time.
- Sampling starts at launch and is more frequent during startup. Record the outcome even if the
  engine fails or stops before readiness. Keep typed failure reasons and figures, not log text.
  Outside a controlled session, development tooling records a failed start only on an explicit
  engine refusal. It omits exits of unknown readiness.
- Memory windows run from readiness to stop. The last window includes the stop reason. On restart,
  the backend matches a surviving workload to its recorded launch and resumes the same timeline.
  Only the open window and readings during downtime are lost. If the engine ended during downtime,
  record that once without inventing an end time. If a replacement obscures the previous engine's
  end, record the cause as unknown.
- For each chat attempt on a local deployment, the router records size, concurrency, outcome
  and timing on its own clock.
  Batches use offsets from the hosting node's ready time and retain clock uncertainty, sequence
  and interval when known. A router restart breaks continuity.
- Summaries count outcomes, tokens and peak concurrency without sampling. Beyond a per-deployment
  budget, sample individual attempts at random. Distinguish discarded samples, lost attempts and
  attempts that couldn't be matched to a launch. Never assign an unmatched attempt to another start.
- Only an explicit engine response establishes a memory refusal. Its absence doesn't prove memory
  was sufficient. Caller errors and wake timeouts aren't engine failures.

### Controlled development measurements

```mermaid
sequenceDiagram
  participant C as Caller
  participant D as Development tooling
  participant W as Workload
  participant O as Observability
  opt Planned experiment
    C->>D: Reserved attempt and frozen requirements
    D->>D: Prepare, then check inputs and safety limits
  end
  D->>W: Launch and observe
  D->>C: Verified endpoint and readiness
  loop Separate scenarios
    C->>D: Begin scenario
    D->>C: Start acknowledged
    C->>W: Requests
    C->>D: End scenario with observed load and outcome
    D->>C: End acknowledged
  end
  D->>W: Cleanup
  D->>O: Launch and scenario records
  D->>C: Outcome, cleanup and publication status
```

- Each session owns one launch, even when reusing a cache. It creates no deployment or serving
  eligibility. Expose only an endpoint proven to belong to the launch. Ownership alone isn't
  readiness. The caller supplies traffic and reports actual load; the router sees no requests.
- For a planned experiment, the maintainer fixes the expected launches, workload, required checks,
  comparisons and safety limits before dispatch. The driver reserves each attempt before starting
  it. Uncertain ownership blocks another launch on that host until the owned workload is recovered.
- After preparation and before starting the engine, the launch owner checks the resolved inputs and
  fresh required hardware observations against the plan. Missing or mismatched prerequisites prevent
  the start. This check neither reserves memory nor guarantees that the host stays quiet.
- Before increasing load on a dependent launch, the driver requires a positive assessment of its
  prerequisites. An applicable forecast overrun stops escalation even below a separate emergency
  limit. A post-run assessment cannot interrupt the launch it assesses.
- Measure startup and each scenario separately. Scenarios never overlap. The recorder's cutoff
  is distinct from the caller's end time. A pending read can finish, but the cutoff never moves
  to fill a gap. Closing readings count for the scenario, not as proof of active work.
- To establish simultaneous work, verify progress on the same requests across an acknowledged
  interval and the context held throughout it. Count only readings wholly inside that interval.
  Overlapping calls, queued requests and separate maxima for context and concurrency aren't proof.
- During startup, measure whole-device use on dedicated GPUs or growth in host use on an isolated
  unified machine independently of process attribution. Slow attribution must not delay hardware
  sampling. Keep each observation's own timing and coverage, including before process discovery.
  Compare only overlapping readings from the same pass. Neither series measures a process tree.
- Attempt bounded cleanup even on failure or cancellation. Report unconfirmed cleanup. After an
  abrupt exit, the ownership handle allows recovery of that workload only. An interrupted session
  cannot count as a success.
- For qualification, the caller identifies each planned attempt before starting it. It reports
  which checks from a known test version passed, failed or could not be judged, separately from
  whether the requests succeeded. These are the caller's verdicts, not a replay of the answers.
  Timing results distinguish warmups from measured repetitions and identify the measurement
  boundaries and token counts. Neither the test content nor hashes of that content are recorded.
- A planned workload can include groups of concurrent requests, repeated prefixes and edits to
  synthetic conversations. Keep bounded per-request observations with the scenario: position in the
  workload, history relationships, transport outcome, check results, reported usage and caller
  timing. A missing report does not establish that a request was never sent.
- The caller measures delivery on one monotonic clock. Time to first answer content excludes
  reasoning and metadata. Overlap and rates describe client observations, not engine execution.
  Identify warmups and failed requests. Never infer token counts from input length.
- A caller can close a measured window normally after a wrong answer. Closing the window does not
  establish that the workload finished, its checks passed or every due reading was obtained.
- After writing the records, the session identifies the launch and each scenario by their record
  identities. Recording, cleanup and individual test results are separate outcomes. A finished
  session alone proves none of them.

### Reading the records

```mermaid
flowchart LR
  O[Observability] -->|Records from one or more machines| S[Sizing tools]
  C[Catalog] -->|Matching configuration and release| S
  S -->|Predictions, comparisons and exclusions| M[Maintainer]
  M -->|Plan and receipts for planned experiments| S
```

- Join records by launch and count identical copies once. Conflicting copies cannot establish a
  match. Read intact files even if another file is unreadable. Count orphaned batches as unmatched.
- For a planned set of measurements, the sizing tools compare the caller's expected attempts and
  checks with the records. They report missing or conflicting evidence, not just the surviving
  results. Whether a check passed is separate from whether the measurement can support a fit.
- For shared context without a reported total, judge by-context estimates against loaded peaks
  at verified request limits and parallel counts. Startup alone cannot establish the cost of a
  growing pool. Keep the reported total absent; a full GPU forecast cannot replace a fit.
- For a planned experiment, the maintainer keeps the frozen plan, receipts and original records
  privately. Each launch and scenario identifies its planned attempt even after a partial write.
  A receipt links the attempt to the publication and cleanup acknowledgements. Finding a record
  does not prove the caller received an acknowledgement. Reports omit local recovery details.
- Only a reader that validates the experiment against its plan and receipts may admit its results
  for fitting. Missing evidence cannot become a pass because a reader knows fewer checks.
  A client workload can meet its targets within a sampled window without verifying simultaneous
  engine activity. Report both conclusions separately.
- Compare a forecast only with an observation of the same quantity, pool and phase. An attributable
  overrun can disprove it even when a separate criterion excludes the launch from fitting. A charge
  for a whole process cannot by itself disprove an allowance for one part of that process.
- A strict comparison accounts for every expected launch and scenario, including missing attempts.
  Match artifact binding, builds, machine, settings, measurement method and source. Unknown build
  or catalog revisions cannot establish a match. Keep requested, derived and reported values distinct.
- Fit independent launches of the same configuration and hardware class. Accept another release
  only where the engine line declares equivalent sizing for that configuration. Explain exclusions:
  simulated readings, layers left off the GPU and full GPU starts capped by maximum context cannot
  establish demand. Unknown placement cannot establish full placement.
- Keep startup, readiness and load separate. Use at most one successful, fully measured scenario
  per controlled launch that reached the intended load. Never substitute another kind of reading
  for missing or ambiguous evidence. Explain exclusions rather than choosing by record order.
  Repeated windows are not independent launches.
- A batch establishes completions within a memory window only if its timing uncertainty fits inside
  the window. It cannot explain which request caused a peak. Missing batches don't prove inactivity
  or invalidate an independent measurement of memory reserved at readiness.
- Judge comparability, prediction accuracy and demand with safety margins separately. A partial
  peak is a lower bound: it can disprove safety, but cannot support a fit, a smaller margin or a
  safety claim. An upper bound above demand is inconclusive. Startup can include temporary use of
  free memory; on unified machines that memory competes with the host.
- An independent hardware check requires on-time samples throughout startup, at least one overlapping
  workload reading, no hardware reading below its paired workload reading and no hardware sample
  above demand.
  Excess hardware use alone doesn't prove a workload overrun. A pass cannot fill attribution gaps.
- Test the same proposed equation on training and independent launches. Conclusions apply only to
  the settings and phases tested. Replay placement with the original pool inputs and capacity rules.
  Missing claims cannot establish free capacity. A projection is not an offer.

## Resources

### Telemetry records

Each record has its own identity and refers to one launch. [Storage](storage.md#telemetry-records)
owns where records live and how long they survive.

- **Launch:** resolved inputs, memory mode, estimate or claim, machine, builds, startup readings,
  outcome and sharing eligibility. Keep pre-launch free memory only when observed before startup.
  Controlled launches include the session outcome. For capacity comparisons, keep the policy
  and pool inputs at decision time.
- **Memory:** peaks, attribution, measurement method, coverage and gaps by pool, plus the load
  for each controlled scenario. Host memory follows the [runtime](runtime.md) contract.
- **Request batch:** load summary, sampled attempts and continuity for one engine start.

- For ordinary and controlled launches, a bounded startup summary identifies the stages observed,
  where their times came from and how certain they are. It keeps the cost of reading each source
  and distinguishes skipped readings from attempts that returned no usable value. It notes when
  gaps outnumber the details retained. It never includes engine log text.
- For one verified engine start, the summary can show how far apart the runtime captured startup
  messages. Each stage uses its first recognized message, relative to the first recognized message
  of any stage, even if another occurrence took longer. It keeps no raw capture timestamps.
  - The native launcher timestamps a read; Docker timestamps a log record. Several messages can
    share a timestamp. Missing or unreliable timestamps and ambiguous ordering leave distances unknown.
  - Buffering and wall-clock changes can distort these distances. They do not locate work on the
    launch clock, measure engine activity or explain a delay. They never reduce unexplained time
    or count toward memory coverage or safety.

## Components

### Observability

#### Responsibilities

- Keep a common local format for all writers and readers. Preserve local identities, start times
  and launch arguments with sensitive values masked. Use bytes and milliseconds, except for
  caller timings and acquisition durations measured in microseconds.

#### Boundaries

- Never decide placement or change the [catalog](catalog.md). Sizing changes require maintainer review.
- Never perform disk work on the request path. Bound memory use and drop samples under pressure,
  not summary counts. Flush open batches on clean shutdown. A crash loses at most the open batches.

## Invariants

- Recording is best effort. Slow readings and failed writes never delay or fail launch, readiness,
  serving or shutdown. Unknown values stay absent, not zero.
- A build identifies its catalog only when using the bundled catalog without additions.
  A different catalog doesn't erase the recorder's own revision.
- Attribute a reading only to the launch and window that cover its entire acquisition. Late
  attribution cannot move it across a boundary. A partial reading remains usable for the pool it
  measured. A total requires simultaneous readings, never separate peaks. Only an isolated
  development measurement can attribute host-wide growth to one workload.
- Coverage starts at launch. Only verified non-execution or a valid upper bound for the affected
  pool and period can cover a startup gap. Even complete sampling cannot rule out spikes between reads.
- Count a previously measured GPU as released only for a reading begun after Dotcore requested
  a stop. The runtime must accept the request and the process must still be running.
  A complete process list must show neither the workload nor any new process since its last
  measurement on that GPU. Later reappearance invalidates release.
  Track release separately from measured zero. It covers only that GPU's slot; totals require actual
  readings for the host and all other GPUs in the same pass. A serving window is complete only
  when every reading due was measured or accounted for by a confirmed release.
- Nothing leaves the machine without site consent. Sharing is off by default. Never share launches
  outside the master catalog, upstream deployments, launches with custom arguments, simulated or
  development launches, names, host names or runtime workload identities.
- Never record prompts, responses, route names, caller or user identities, IP addresses, GPU serials,
  image references, paths, secrets, free text, sensitive argument values or logs. Telemetry is not
  usage accounting, billing or per-user analytics.

## Future direction

- Summarize memory and speed by launch, context and concurrency over a reporting window.
- Use contributions across sites to evaluate sizing, safety margins, failed starts and expected
  speed by model and GPU.

## Open decisions

- Which reports or records may be shared, and how does consent change with data categories?
- How are shared identities and times protected, and how do records reach the sender?
- What does the receiving service accept and retain? How can a site change or stop sharing?
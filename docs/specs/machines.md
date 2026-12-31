# Machines

A machine's hardware facts, the execution targets it offers, and whether a workload fits in its
memory. The site manager owns the reconciled inventory of that hardware. The capacity component
turns it into memory pools, occupancy and fit.

Code: `backend/node_hardware/` (hardware facts, signal sampling, declared machines),
`backend/core/src/hardware/` (attribution, capacity), `backend/nvml/`, `backend/host_process/`.

## Capabilities

- See configured machines, their hardware, GPU facts and resource use, with fleet summaries and
  per-machine detail.
- Discover the GPUs present on a machine, for every supported vendor, apart from how the site uses
  them.
- See which deployments use each GPU, when attribution is authoritative.
- Check whether a configuration fits a target for a scenario you choose (context per request,
  parallel requests and an optional total context), against free memory by default or total memory
  on request.
- See how far each context value can go on a target and why, and start a new deployment's context
  values within that.
- See when context values are overcommitted, and what the engine then does.
- Preview the memory a deployment would use on its target, beside what already runs there.
- Use machines with several GPUs of different sizes. Each target is judged on its own GPUs.
- Run development sites and tests on declared machines without their hardware. Real hardware only
  qualifies that a machine's readings match its description.

## Architecture

```mermaid
flowchart TB
  HW["Real hardware or declared machine"] -->|"readings"| NA["Node agent"]
  NA -->|"hardware observations"| INV["Site manager: reconciled inventory"]
  REC["Node-local reconciliation"] -->|"attributed memory per deployment, in node status"| CTRL["Workload controllers"]
  CTRL -->|"deployments with attributed memory and claims"| CAP["Capacity component"]
  INV -->|"memory facts, target mapping"| CAP
  IC["Inference controller"] -->|"resolved sizing estimates"| CAP
  CAP -->|"verdicts, previews, largest fits, starting values"| IC
  CAP -->|"node memory projection"| API["Management API"]
  CAP -->|"fit as if members released"| MS["Model scheduler"]
  IC -->|"compatibility, recommendations, estimates"| CL["Clients"]
  API -->|"memory views"| CL
```

- Node agents observe hardware. The site manager reconciles those observations into an inventory,
  per node, device and target.
- Workload controllers attribute measured memory to their deployments from each hosting node's
  status and hand it to the capacity component as occupancy.
- The capacity component evaluates the inventory and answers every memory question, the model
  scheduler's included ([scheduling](scheduling.md#waking-a-swap-group-member)).

### From observations to an answer

```mermaid
flowchart TB
  OBS["Platform and GPU observations, with freshness"] --> INV["Reconciled inventory"]
  INV -->|"reads"| ADM["Owner admission"]
  INV -->|"memory facts, target-to-device mapping"| CAP["Capacity component: builds pools"]
  subgraph IC["Inference controller"]
    COMP["Compatibility read"]
    RECS["Model recommendations"]
    EST["Resource estimates"]
  end
  CAP -->|"verdicts, previews, pools"| IC
  CAP -->|"verdicts, previews, pools"| MV["Site memory views"]
  IC -->|"drawn by"| CL["Clients"]
  MV -->|"drawn by"| CL
```

- The site manager reconciles platform and GPU observations attributed to targets, each with an
  explicit freshness. Owner admission reads this inventory, never runtime, node agent or console
  snapshots directly.
- The capacity component reads each node's memory facts and the target-to-device mapping from that
  inventory and builds pools itself. It never reads node-local transport or runtime backends.
- The inference controller's compatibility read, model recommendations and resource estimates, and
  the site's memory views take their verdicts, previews and pools from the capacity component.
  Clients draw them and hold no fit, headroom or starting-value rule.

### Attributing memory to deployments

```mermaid
flowchart TB
  HC["Node hardware collection"] -->|"per-process observations"| SCOPE["Owner-neutral attribution scope"]
  RB["Runtime backend"] -->|"process identity, memory report"| SCOPE
  SCOPE --> MREC["Inference controller: node-local reconciliation"]
  SCOPE --> AREC["Apps controller: node-local reconciliation"]
  MREC -->|"memory or unavailable, with reason"| ST["Node status"]
  AREC -->|"memory or unavailable, with reason"| ST
```

- Each workload controller's node-local reconciliation attributes its workloads' GPU memory from
  the hosting node's per-process observations, matched by the runtime's node-qualified process
  identity, or from the runtime's own process-memory report when it gives one. It reads them from the
  workload's first running observation.
- Every section of one node status attributes from the same hardware collection, runtime reports
  included.
- Both workload controllers apply one owner-neutral attribution scope that owns no product state, so
  the two never attribute the same hardware differently.
- Memory that can't be attributed reads as unavailable with its reason, never as a device-wide value
  or a false zero.

## Resources

### Machine description

Hardware as data: platform, host memory, and each GPU's memory and architecture. Real readings,
declared machines and tests all describe hardware in this one form.

### Hardware observations

- Observations cover every production-supported GPU vendor on a node, independently of configured
  execution targets. They don't establish execution readiness or allocatable capacity, which the
  capacity component derives from them as memory pools and occupancy.
- An empty or unavailable vendor observation stays explicit, apart from absent hardware or an
  unhealthy machine.
- Each GPU states its memory architecture: dedicated memory, or unified allocation from the node's
  host memory.
- On unified nodes, host memory facts, including available memory, describe the shared memory. Host
  memory is never reported as GPU memory.
- Host available memory counts what the operating system can reclaim without displacing application
  memory, file cache included. Used memory is the total minus available.
- Each dedicated GPU reports its own total and used memory, with driver-reserved memory counted as
  used. GPUs of different sizes on one node stay distinct facts.
- The inventory keeps each node's memory facts on their own, for every GPU and the host, including
  host-only nodes and nodes without targets. It maps each target to its configured GPUs' facts and
  its node's host memory, from the same reading, so a target is judged by its own GPUs, never by
  another GPU on the node.
- Used and available memory are passing facts, never kept in a deployment snapshot.

### Execution target

Where workloads run on one node: one concrete supported platform, the exact GPUs its workloads
receive, and one typed model or app runtime binding.

- Configured devices name individual GPUs, and a workload uses the target's whole device set.
- Targets on one node may name overlapping GPUs, so a node can offer single-GPU and multi-GPU
  targets at once. Overlap and shared runtime infrastructure imply no reservation or exclusive
  ownership.
- Each target has a display name, unique among its node's targets and set when the node is declared or the target is added by a re-scan. It's for presentation only, never an identity, placement or snapshot input.
- Targets change only through an approved re-scan of the owning node ([access](access.md#re-scanning-a-nodes-targets)).
- The classification of a replacement: the same node and target identity with the full declaration equal is unchanged; the same identity with a declaration difference is changed; differing identity is added or removed. A no-op replacement changes no bytes.
- Removing or changing a target that has a deployment, including one pending teardown, refuses the whole replacement; no force path and no re-placement of the remaining deployments. The rest of the site (nodes, other targets, deployments, routes) is untouched.
- Platform validity depends on the runtime binding. Docker targets declare a Linux platform. Native
  targets declare the host platform, darwin/arm64 included.
- A target's platform, devices or runtime binding can't be removed, re-parented or altered while
  accepted deployment or cleanup intent references it, except when removing its node withdraws that
  intent.

### Memory pool

Memory a target draws from.

- One pool per dedicated GPU, and one host pool per node, shared by unified GPUs and host-memory
  estimates. A target draws from its own GPUs' pools and its node's host pool.
- A workload's **total memory use** is all the memory it takes from a unified host pool: its
  accelerator allocations and its processes' own memory. The hosting node reads it from the memory
  attributed to the workload, adding its runtime backend's memory use
  ([runtime](runtime.md#runtime-backends)) where attribution covers accelerator allocations only,
  as on NVIDIA unified GPUs; it is unavailable when a reading it needs is missing.

### Occupancy

What is in use in a pool.

- Measured use, attributed per deployment where workload controllers attribute it, other use, and
  claims.
- A local model deployment holds memory from when its start is accepted. What it holds counts by
  what its node currently reports of it, until its node confirms it paused, removed, or failed in a
  way that ended its process; a confirmation stays true when the node goes silent:
  - Nothing current: it claims its resolved estimate. Missing use never counts as zero.
  - Its process starting, or not measured yet: it claims its estimate, less the use measured for
    it.
  - Its process loaded and measured: it counts its measured use. Where nothing can measure it, its
    estimate stands for its share of the pool's measured use.
  - Its process gone: only use still measured for it.
- A node's confirmation of a pause, removal or failure is lifecycle evidence; memory still comes
  only from current reports.
- For deployments claimed while running, count the larger of the estimate and measured use while
  the process is loaded, even without a reading. This applies to full GPU deployments and, by
  context, to engines that grow after readiness or load an enabled option on first use.
- On unified memory a deployment's estimate is the accelerator and host estimates together, sized
  to cover the workload's total memory use ([catalog](catalog.md#sizing)). Where measured use
  covers only accelerator memory, as on a GB10, this counts host use twice; whole-pool claims carry
  no host estimate.
- A **whole-pool claim** is all the memory the target's pools can give the deployment, with one
  definition on both memory architectures: the memory free there, after what runs and what other
  deployments claim, less the headroom fit keeps. That is the smallest dedicated GPU's room on each
  GPU it uses, or the host memory less the host pool's headroom on unified memory, where it covers
  the workload's total memory use, its processes included. A dedicated GPU whose use isn't freshly
  read counts its total as free, less what other deployments claim there. Another workload's claim
  of unknown size is left out and named. A not-sized deployment by context claims it until it's
  measured. It makes fit read "nothing else fits here" and blocks nothing.
- The whole-pool claim is fixed at creation, not read again at each start. A deployment paused, then
  resumed after other workloads started, keeps its claim, so its pool can read over its total.
- Application deployments occupy pools by the GPU memory attributed to them, in the host pool on
  unified GPUs. They carry no estimate and claim nothing.
- A sleeping model deployment ([scheduling](scheduling.md#scheduling-rule)) is outside occupancy once
  its node confirms the pause: it has no measured use and no claim until it wakes. Fit never refuses
  a wake ([scheduling](scheduling.md#waking-a-swap-group-member)), so a deployment started while
  another sleeps can make the next wake fail.

### Demand

A resolved sizing estimate turned into bytes per pool on one target, so a launch across several GPUs
needs no new shape.

### Declared machine

The description a node reports instead of its real hardware.

- A node observes either its real hardware or a declared machine, never both.
- It's resolved when the node is created, from GPU descriptions on a default simulated host or from
  a whole named machine, and kept with the node.
- The node reports it through the same observations as real readings, so reconciliation and
  capacity treat it like a real machine.

## Components

### Capacity component

#### Responsibilities

- Evaluate memory pools, occupancy, demands, fit, the largest fitting total context, the context
  per request every parallel request can use at once, the starting context values, the largest
  fitting value of a memory parameter, target ranking and placement previews.
- Find a memory parameter's largest fit by probing estimates the caller computes at chosen values,
  judged on every pool under the same room as the total context's largest fit. The fit stops where
  more of the value no longer changes the estimate, but never below the value sizing picks, stays
  within the parameter's range. When nothing fits, even at the minimum, or the value never changes
  the estimate, the parameter has no fit.
- Judge fit per pool against free memory (total less occupancy) less a headroom per pool, or against
  the total on request. The host pool's headroom is larger, because unified GPU memory competes with
  the operating system and can't be paged out. It keeps room for the operating system only: on
  unified memory a workload's own processes count in its resolved host estimate.
- Find the largest fitting total context and context per request the same way for each caller,
  whether it sizes a profile's defaults or a configuration's values as given.
- Round the largest fits of total context and context per request down to a multiple of 1Ki
  tokens. With per-request shares, round the context per request and derive the total. A fit below
  the context floor is no fit.
- For an operator's context values, answer each context field's upper bound with its reason: the
  model's maximum context, the engine's maximum, the largest fit, or more than the engine can use.
  The context per request is at most the total context the operator set, but its answered bound
  doesn't include that total: clients cap it there. Also answer the derived total for those values.
- For a shared pool without a total, bound only the request limit by the estimated peak at the
  selected parallel count. Warn about contention separately from fit. Never infer a total or a
  limit that every parallel request can reach together.
- Judge, in one place, whether context values are overcommitted, and the consequence: what the
  engine release's context behavior says a full pool does at the resolved host cache value. Active
  requests failing and requests being recomputed are warnings; requests swapping to host memory
  carry no message.
- Start a new deployment's total context at the derived total, capped at the largest fit, not at
  all free memory. Context per request is lowered only when one request at that size can't fit. A
  start capped below the derived total is overcommitted and carries its consequence. Clients
  propose this starting value and supply it; a request that omits the total context gets the
  uncapped derived total of [model resolution](models.md#resolving-a-deployment).
- Produce the placement preview a view draws for a target: each pool's occupancy with the new
  demand and the fit line.
- Produce the node memory projection that site memory views draw for each node: every pool with its
  occupancy, use past the total, and the deployments it can't measure.
- Judge whether a demand fits a target as if chosen workloads released what they hold, their
  measured use and their claims alike. All the questions of one scheduling decision read one
  snapshot of the node, so they see the same readings.

#### Boundaries

- Evaluates data only. Owns no product state and keeps nothing.
- Never reads node-local transport or runtime backends.
- Holds no engine rule. How an engine uses total context comes from its release's context behavior
  ([catalog](catalog.md#engine-release)).

#### Interfaces

- Receive: the site manager's reconciled memory facts and target-to-device mapping; each workload
  controller's deployments with the memory their hosting nodes attribute to them and their claims;
  and the inference controller's resolved sizing estimates.
- Provide: verdicts, previews, largest fits and starting values to the inference controller, the
  node memory projection to the management API, and fit as if chosen workloads released what they
  hold to the model scheduler. Each context field's bound and reason go on the resource estimate
  the deploy dialogs redraw from; whether values are overcommitted, and its consequence, go on every
  answer that carries context values.

## Invariants

- Fit is advice. It never blocks admission and never places a workload, and a claim is never a reservation.
  Context bounds and overcommitted are advice too: they never block a launch.
- Unknown facts give an unknown verdict. Stale facts keep only their totals, so free-memory verdicts
  and largest fits on them are unknown, never false.
- Vendor-wide observations are distinct from configured-device attribution, execution readiness,
  allocatable capacity and scheduling eligibility.
- Fleet summaries never infer per-GPU fit from total capacity.
- Runtime stays the final boundary for realizing a workload.

## Future direction

- Compatibility checks, placement controls, compatible placement and moves, scheduling constraints
  and automated placement.
- Models coordinated across several machines.
- Advanced GPU compatibility.
- Fleet extensions: discovering machines, migrating to replacement hardware, tenant isolation,
  reservations and hardware capability matrices.

## Open decisions

- Whether admission or a scheduler ever enforces fit, and how claims then become reservations.
- Whether sleeping deployments hold memory.
- GPU sharing modes, interconnects and scheduling.
- Placement automation, quotas, reservations and tenant isolation policy.

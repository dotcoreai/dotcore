# Storage

What Dotcore stores, where, and who owns it: artifacts and caches, durable records, node state,
metrics, recent requests, logs and diagnostics, and backups. The artifact manager, the site store,
the node store, observability and the backups manager own them.

Code: `backend/artifact/`, `backend/site/` (site store and node store), `backend/observability/`,
`backend/core/src/{diagnostic,deployment_logs}/` (log transport).

## Capabilities

- See operational health, metrics, logs, traces and freshness, never implying observations that
  don't exist.
- See request, hardware (memory, CPU, GPU use, power, temperature, storage) and per-deployment
  resource metrics per site, machine, device, deployment and route, over a chosen time range,
  starting from a site-wide overview. They share one time axis, with live updates, gaps where
  nothing was observed, and where retained history begins.
- Follow a route's recent requests, or a deployment's recent attempts, live from start to outcome,
  and compare their token counts and timings.
- Read workload and backend diagnostics, apart from platform telemetry.
- See artifact provenance, verification and cache use, and keep artifacts available while
  deployments use them.
- Reclaim image disk no deployment uses, and shared workload storage unused for a configurable time.
- See configured and observed protection honestly.

## Architecture

```mermaid
flowchart TB
  CTRL["Owning controllers"]
  API["Management API"]
  subgraph Manager["Site manager process"]
    SS["Site store: owner records"]
    MS["Site-wide metric store"]
    RH["Recent request history"]
    RT["Inference router"]
  end
  subgraph Node["Each node"]
    AM["Artifact manager: artifacts, caches, Nix roots"]
    NS["Node store: realization state"]
    FW["Metric forwarder"]
    TS["Telemetry records"]
    W["Workloads"]
  end
  SRC["Source components"] -.->|"copies"| BK["Backups manager"]
  CTRL -->|"records, own repository"| SS
  CTRL -.->|"on-demand diagnostic reads"| NS
  AM -->|"verified artifacts"| W
  FW -->|"authenticated node channel"| MS
  MS -->|"queries, live streams"| API
  RT -->|"request lifecycle updates"| RH
  RH -->|"scoped live reads"| API
  IC["Hosting node's model realization, development tooling"] -->|"telemetry sink"| TS
  R["Site manager's inference router"] -->|"request batches"| TS
```

- The artifact manager verifies, stores and transfers artifacts, and keeps their caches and Nix
  roots on each node.
- The site store keeps the owners' records, each owner in its own repository.
- The node store keeps each node's realization state ([runtime](runtime.md)).
- The authenticated node channel is a node's private connection to the site manager, authenticated
  with its site-local node identity ([access](access.md)). It is separate from the node control
  stream ([sites](sites.md#the-node-control-stream)). It carries the node's metrics.
- Observability collects and retains metrics, recent requests, logs, traces and diagnostics. The
  site-wide metric store and the recent request history live with the site manager.
- The backups manager owns backup sets. The components it protects stay authoritative.

### Preparing an artifact

```mermaid
flowchart TB
  AM["Artifact manager on the hosting node"]
  AM --> OCI["OCI: pinned digest"]
  AM --> NIX["Nix: store path for the node's Nix system"]
  AM --> DN["Docker-delivered Nix: build the loader"]
  AM --> DEVI["Node-local development image: inspect"]
  AM --> DEVN["Development-source Nix: evaluate"]
  SRC["Local Dotcore source, or fetch"] -->|"locked revision"| NIX
  OCI -->|"pull"| DOCK["Docker backend's Docker endpoint"]
  DN -->|"load"| DOCK
  OCI & NIX & DN & DEVI & DEVN --> VER["Verify and publish for workloads"]
  AM -->|"preparation output"| NS["Node store, until cleanup"]
```

The artifact manager prepares each artifact on the hosting node, verifies it, and publishes it for
workloads.

- OCI artifacts: it asks Docker to pull the pinned digest for the retained concrete platform, then
  verifies the pinned repository digest and the realized operating system and architecture, with an
  empty variant.
- Nix artifacts: it prepares the store path for the node's own Nix system and verifies the built path
  matches. The flake reference is kept as provenance, not identity. A Nix artifact's package
  provides a native executable or a Docker image.
- A locked revision builds from a local source when one holds it, and is fetched otherwise. The
  store path match verifies it either way.
- Docker-delivered Nix artifacts: it builds the node's loader, runs it against the Docker endpoint
  the Docker backend uses, and verifies the realized image against the identity its image derivation
  records.
- Node-local development images: it resolves an immutable image identity in the node's image store
  and prepares it by inspecting that identity, never pulling.
- Development-source Nix artifacts: it evaluates the store path from the node's own development
  source.
- It publishes verified artifacts of every kind without invalidating content that workloads may
  still use.
- It reports preparation output to its caller and keeps none. The hosting node keeps bounded
  preparation output per deployment in its node store until cleanup is confirmed.

### Recording metrics

```mermaid
flowchart TB
  subgraph Node["Each node"]
    WR["Writers: own measurements"] -->|"typed samples with observation time"| FW["Metric forwarder"]
  end
  FW -->|"authenticated node channel"| MS["Site-wide metric store: epoch-aligned buckets"]
  MS -->|"queries, live streams"| API["Management API"]
```

- Writers own measurement and observability owns retention.
- Every node sends its metrics through a node-local forwarder to the site manager over the
  authenticated node channel. A node writes only metrics it measured about itself.
- Metrics are typed, with stable identity labels, and aggregated into time buckets aligned to the
  epoch, so all sources share timestamps. They're served as queries and live streams through the
  management API.
- A metric sample carries its observation time. Alignment across nodes assumes synchronized node
  wall clocks.
- A gauge reading stays valid only for a bounded time.

### Keeping recent requests

```mermaid
flowchart LR
  R["Inference router"] -->|"request lifecycle updates"| RH["Recent request history: per route and per deployment"]
  RH -->|"one scope's rows: snapshot, then changes"| API["Management API"]
  API --> MC["Management client"]
```

The router publishes each request's lifecycle
([inference](inference.md#publishing-request-lifecycles)), and observability keeps recent ones in
the site manager's memory, apart from the metric store.

- The router measures and observability keeps, as for metrics. Charts read the metric store, never
  the recent request history, so they don't depend on what it keeps.
- A row changes in place as its request or attempt moves through its lifecycle, and finishes once.
- Rows are lossy operational telemetry:
  - Updates the history can't take, dropped on the way or past the in-flight bound, are counted per
    scope, so a read shows that rows may be missing or stale rather than implying they're complete.
  - A row whose end never arrives is ended without an outcome, so no row stays in flight forever.
- Only the management API serves it, as a live read of one route or one deployment at a time: the
  scope's rows, then each change. A reconnect gets the scope's rows again and replaces what the
  client held. It never serves rows across scopes, and a missing or unknown scope is refused.
- The inference API, the share entry point and the metric store never serve it.
- A slow reader never delays inference or the history; it is cut off and reconnects.

### Reading diagnostics

```mermaid
flowchart LR
  CTRL["Owning controller"] -->|"on-demand read"| HN["Hosting node: diagnostics, preparation output"]
  HN -->|"protected values removed"| CTRL
  MD["Management diagnostics"] -->|"on-demand read"| BL["Each node: retained backend logs"]
  BL -->|"paths removed"| MD
  HN -->|"failure diagnostics in status"| DR["Deployment record"]
```

- The owning controller reads a node-hosted deployment's diagnostics on demand from the hosting
  node's local runtime. Preparation output is read the same way.
- Management diagnostics read each node's retained backend logs on demand from that node.
- On-demand reads cross neither the node agent nor observability, and aren't retained.
- Bounded failure diagnostics a hosting node reports in deployment status are kept on the deployment
  record.
- The hosting node removes secret values from deployment diagnostics, and each node removes
  filesystem paths from backend diagnostics, before the data leaves the node. Model failure output
  hides paths too; application failure output and preparation output keep them.

## Resources

### Artifact identity

- An immutable remote artifact is identified by its OCI digest or its evaluated Nix store path.
- A Docker-delivered Nix artifact is identified by its loader's store path. Its loader program and
  Docker launch reference derive from that store path alone, so neither the catalog nor a snapshot
  names a loader or holds a Docker reference.
- A Docker image ID is never an artifact identity, except for node-local development images, which
  are identified by image ID.
- Development-source artifacts are identified by their evaluated Nix store path. The flake reference
  and package are provenance.

### Launch identity

- Every app service and engine artifact selection keeps an immutable launch identity before
  realization: an immutable remote artifact or a development artifact.
- The node named by the exact placement pins a node-specific launch identity once: a local
  development image ID, checked against the retained platform, or a Nix store path for its own Nix
  system, evaluated from its development source or chosen from a locked artifact's catalog store
  paths.
- A target whose runtime launches from artifact references alone, such as a simulated one, pins
  without Nix or Docker, and never resolves, builds, loads or roots artifacts. It pins a synthetic
  identity of the same shape, or any of a locked artifact's catalog store paths.
- The owning controller keeps the pinned identity and never resolves it again for the same
  deployment. Development workload tooling pins its transient workload the same way on the node that
  runs it.

### Site store

- The owners' records, kept durable on the site. Each component keeps authority over its own
  records.
- Each deployment's lifecycle generation mark: the highest generation handed out, so a lifecycle
  generation is never reused.

### Node store

- The hosting node's disposable realization state, cleanup evidence, resolved launch identities and
  bounded preparation output, apart from site store records.
- Owners learn of it only through accepted status and on-demand diagnostic reads.

### Nix roots

- Every Nix artifact a node pins keeps a garbage-collector root while the node pins it. The root is
  released once the deployment's cleanup is confirmed. Transient development workloads and synthetic
  launch identities root nothing.
- Roots are derived from the node's pins, can be recreated, aren't records, and need no backup.

### Docker image cache

- Docker images realized from Nix artifacts are a machine-wide cache. Only
  [machine cleanup](#machine-cleanup) releases them.

### Machine cleanup

Operator-triggered cleanup of one machine's disk.

- It releases a Docker image realized from a Nix artifact only when no Nix root on the host keeps its
  loader, and never removes an image a container uses.
- It removes shared workload storage, from any site on the machine, that no container mounts and no
  workload has used for a retention period.
- Storage shared by an app, which teardown keeps, is removed only by this cleanup
  ([storage placements](apps.md#app-storage)).

### Telemetry records

- A node-local dataset of record lines written through observability's telemetry sink, one file per
  day. Lines carry identifiers, sizes, typed reasons and masked launch arguments, never log text,
  paths, image references or protected values. An unknown value stays absent, never zero.
- The hosting node writes its engine starts and their memory, development tooling writes its own
  measurements, and the site manager's inference router writes request batches into the manager's
  own records, beside its node's lines ([telemetry](telemetry.md)).
- Development tooling can record in the configured node folder before a site exists or a server
  starts. See [site configuration](sites.md#site-configuration) for when site cleanup can remove those records.
- The hosting node writes one launch line per engine start of its local deployments: the resolved
  launch inputs, the machine, the start peak of its memory readings from the start, and how the
  start ended. A failed or stopped start is recorded with its figures, not only a ready one.
- A start keeps its number and ready time across backend restarts: the node finds the running
  engine's line on disk by its workload instance. A line still running is written again in each new
  day's file with the same record ID, and readers count it once.
- A node keeps its day files for a bounded age and total size, removing the oldest day first.
  Only the node's own site folder is pruned; a folder that development measurements write to by
  choice or that sizing reads is never pruned.
- Development measurements recorded in the site folder are kept: a day file holding a development
  launch line or any later measurement of it is never removed and doesn't count toward the size.
  A file too damaged to tell is kept too.
- The current day's file and the two newest files are never removed, even when they alone exceed
  the size, so a running engine's repeated line always stays. Each engine start number is kept as
  it is given out, and a removed launch's highest one too, so a later start never reuses a launch
  key, even when its line was never written or its day file can't be read; if that record can't
  be read, nothing is removed. A failed removal is retried later and never stops recording.
- A request batch covers about a minute of one engine start's requests. Its load summary counts
  every request by outcome, with the most running at once and the tokens. Each request's sizes,
  timing on the router's clock and outcome are a sample: within an hourly budget per deployment
  every request has one, past it a random share, and the batch says how many it dropped. Never
  recorded: prompts, outputs, caller identity, keys, route names or anything per user.
- Batches name their engine start by the start number and ready time the hosting node reports. A
  request whose engine start can't be told, such as one running across a restart, is left out of
  every batch and only counted, never attributed to another start.
- Recording is best effort: a failed write or a slow reading never delays a launch, readiness, a
  stop or a request. Request measurement does no disk work on the request path and holds bounded
  memory; under pressure it drops samples, never counts. A clean shutdown writes the open batches,
  and a crash loses at most them.
- Controlled development sessions and their scenario measurements follow
  [telemetry](telemetry.md#controlled-development-measurements).
- Telemetry records have no query, export or console surface. They're read only to fit catalog sizing constants
  per hardware class. A configuration's fit uses the records of its own release and of releases its
  engine line says hold memory the same way, except for configurations it names.

### Recent request history

- One row per public request on its route, identified by the request's identity, and one row per
  attempt on its deployment, identified by the request's identity and the attempt's number
  ([inference](inference.md#publishing-request-lifecycles)). A row keeps its identity and start; its
  state and measurements change until it finishes.
- A row keeps its state, start and finish times, its route and deployment, how many attempts a
  route's request took, token counts and timings. It never keeps request content
  ([observability](#observability)).
- Each route and each deployment keeps its own rows: every one in flight, up to a bound, and a
  bounded number of the latest finished, by finish order. A busy scope never pushes out a quiet
  one's rows.
- Kept in the site manager's memory only. A restart starts it empty, and deleting a route or
  deployment drops its rows. Identities are never reused, so a new route or deployment with the
  same name starts empty.
- Not a record, and needs no backup.

### Backups

- A backup is custody of copies, never a transfer of the source's authority.
- Nothing is protected until coverage is supported and configured. Native workload logs, preparation
  output and live process records sit inside the site folder and fall under the open backup coverage
  decision.

## Components

### Artifact manager (artifact role)

The artifact manager also owns catalog declarations ([catalog](catalog.md)).

#### Responsibilities

- Own product artifact verification, storage, transfer, inventory and cache lifecycle.
- Coordinate one writer per publication across backend processes that share an artifact cache.

#### Boundaries

- Sharing cache custody grants no shared site authority.
- A cache's location never defines product inventory or desired state.

### Site store

#### Responsibilities

- Give each owner its own repository for its records.
- Keep records independent of the storage implementation.
- Report a write failure without undoing the accepted in-memory change
  ([sites](sites.md#invariants)).
- Refuse later reads and writes after a write whose outcome is unknown, so it never shows state that
  may not be durable.

#### Boundaries

- Owns no product state, app data, artifact bytes, telemetry or secrets.
- Never becomes an authority that competes with the running site's in-memory desired state
  ([sites](sites.md#invariants)).
- Never holds node realization state. The node store keeps it.
- Site-local durability doesn't allow several backend controllers for one site at once. Shared
  controller authority needs separate state coordination.

### Node store

#### Responsibilities

- Keep each node's realization state on that node ([node store](#node-store)).
- Refuse later reads and writes after a write whose outcome is unknown, like the site store.

#### Boundaries

- Is neither product state nor an authority over the deployments it realizes.

### Observability

#### Responsibilities

- Own collected and retained metrics, logs, traces, diagnostics and alerts.
- Own the site-wide metric store, hosted with the site manager behind a backend-neutral boundary.
- Own the recent request history, in the site manager's memory
  ([keeping recent requests](#keeping-recent-requests)).
- Keep the node-local telemetry records, the site manager's request batches included.

#### Boundaries

- Doesn't own node health, deployment status, operation status or routing readiness.
- Direct diagnostic access doesn't transfer ownership of retained logs.
- Access to logs doesn't imply durable retention or complete history.
- Never keeps prompts, replies, credentials, headers, failure text or caller identity in the recent
  request history, and never rebuilds it from metrics or logs.

### Backups manager

#### Responsibilities

- Own backup sets.

#### Boundaries

- Source components stay authoritative for the records it protects.
- Never implies a backup or recovery guarantee without supported, configured coverage.

## Invariants

- Where data is stored, or over which protocol, never changes who owns it.
- Catalog declarations, artifact bytes and caches are distinct from each other, and from app and
  customer data and backups.
- Recording metrics, recent requests or telemetry records never slows the work measured.
  All three are operational, never per-user usage accounting.

## Future direction

- Artifact metadata, immutable revisions, transfers between machines, cache visibility and automatic
  cleanup.
- Customer-configured local, network and object storage, through storage adapters.
- Broader resource and workload telemetry, diagnostics and durable history.

## Open decisions

- Artifact and storage adapters, and registry credentials.
- Cache management: stale staging cleanup, automatic image cleanup, model cache garbage collection,
  OCI and development image cleanup, build cache policy, and the artifacts of abandoned site or node
  folders.
- Supported storage backends and protection enforcement.
- Backup coverage, app data protection, retention, recovery objectives and restore coordination.
- Audit and batch result retention, and how telemetry is aggregated and kept beyond a node's local
  records.
- Health thresholds, metrics export requirements and external time-series backends.

# Sites

A site is one Dotcore installation: one or more machines, each a node, managed together. The
site manager holds the site's authority, and a node agent on each machine reports its hardware.

Code: `backend/site/` (site authority, stores, desired views and fencing, membership), the node
connection in `backend/core/src/server/`.

## Capabilities

- Create a site on one machine, then add and remove machines.
- See each node's membership, health, connection and maintenance state, and which node runs the site
  manager.
- Keep serving on every node while the site has no connection to Dotcore's cloud
  ([access](access.md#invariants)).
- Reset a stopped site, then provision its workers again ([access](access.md#connecting-nodes)).
- Delete a stopped site, with the runtime resources it owns on its machine.
- Re-scan a node and replace its complete target set with your approval, keeping the node's
  identity, trust, addresses, deployments and routes ([access](access.md#re-scanning-a-nodes-targets)).

## Architecture

```mermaid
flowchart TB
  CTRL["Owning controllers"]
  API["Management API"]
  CAP["Capacity component"]
  subgraph Manager["Site manager process"]
    AUTH["Site authority"]
    INV["Reconciled inventory"]
    ING["Observability ingest"]
  end
  subgraph Node["Each node"]
    REC["Node-local reconciliation"]
    NA["Node agent"]
    FW["Metric forwarder"]
  end
  CTRL -->|"owner intent"| AUTH
  AUTH -->|"node view"| REC
  REC -->|"status, cleanup evidence"| AUTH
  AUTH -->|"admin requests"| NA
  NA -->|"observations"| INV
  NA -->|"hardware signals"| FW
  FW -->|"metric buckets"| ING
  INV -->|"owner admission"| CTRL
  INV -->|"reads"| API
  INV -->|"reads"| CAP
```

- The site manager owns site identity, membership, topology and the reconciled inventory.
- Each node runs node-local reconciliation for the deployments placed on it, on behalf of the
  workload controllers.
- The node agent reports the node's hardware and runs node administration. It never touches
  workloads.

### Distributing node views

```mermaid
flowchart TB
  IC["Inference controller"] -->|"owner section"| SNAP
  AC["Apps controller"] -->|"owner section"| SNAP
  subgraph SM["Site manager"]
    SNAP["Desired site state"]
  end
  SNAP -->|"derive"| VA["Node view for node A"]
  SNAP -->|"derive"| VB["Node view for node B"]
  VA -->|"install atomically"| RA["Node A reconciliation"]
  VB -->|"install atomically"| RB["Node B reconciliation"]
  RA -->|"typed status per owner"| SM
  RB -->|"typed status per owner"| SM
```

The site manager derives one complete, revisioned node view per node from the desired site state.
Each node installs its view and reconciles toward it.

- Distribution, acknowledgement and fencing are generic control-plane capabilities. Typed owner
  sections inside a view keep each controller's authority.
- A node view holds only the destination node's realization configuration and typed owner intent.
  Unrelated topology, route policy, scheduling rules, trust custody, upstream credentials, artifact
  bytes and mutable cache state stay out of it.
- An app's owner section carries a linked route's identity and name as part of its launch, never
  route policy or live availability.
- A node installs each view atomically and reports typed controller status without becoming a
  product-state owner.
- Transport acceptance isn't workload readiness. One owner section's progress never gates another's
  status.
- An invalid owner assignment fails only that deployment. It doesn't reject the node view or freeze
  other owners.
- A node that rejects a whole view leaves its deployments unconfirmed once its last status no
  longer covers them. The site manager shows the rejection on them until the node accepts the
  current view, goes silent or is replaced.
- Owners never resolve development artifacts or probe app data. The hosting node does both.
- The node view is disposable and read-only. Every node, the site manager node included, realizes
  workloads only from it.

### Re-scanning a node's targets

The flow, its approval and its failure rules are in [access](access.md#re-scanning-a-nodes-targets).
What the site owns:

- The site manager is the authority for a node's target set. It validates the whole replacement
  against the node's committed targets, the whole site and the deployment guard, and records it
  durably before the affected node installs it.
- Target inventory, observation configuration and bootstrap digest do not form one atomic
  cross-machine commit. The order is the guarantee: the manager records the replacement, the node
  installs the committed projection and does not serve until it has, and the node is started again
  before it serves.

### The node control stream

```mermaid
sequenceDiagram
  participant N as Node incarnation
  participant SM as Site manager
  N->>SM: Open authenticated stream
  N->>SM: Current observations and status again
  loop While the stream is open
    N->>SM: Observations, typed status, idle heartbeats
    SM->>N: View publications and acknowledgements
    SM->>N: Periodic view republication
  end
  Note over N,SM: Silence past a bound lapses contact
  Note over N,SM: A closed stream disconnects the node
```

Each node incarnation holds one long-lived authenticated stream to the site manager. Observations
and typed controller status flow up. View publications and acknowledgements flow down.

- The site manager accepts or rejects each message on its own, under the generic fencing.
- A newer stream of the same incarnation replaces the older one.
- On every stream open, the node sends its current observations and status again. Neither end
  buffers node state across a reconnect.
- Any message counts as contact. An idle node sends a heartbeat, and contact lapses after a silence
  bound. Metrics, which travel over the [authenticated node channel](storage.md#architecture),
  never count as contact.
- When a stream closes, its node is disconnected at once, unless a newer stream of the same
  incarnation replaced it.
- A new incarnation is admitted only after the previous incarnation's stream has closed or fallen
  silent.
- A node that is no longer a member of the site is told so, and its stream ends. It never receives
  an empty view, so it never reads its removal as an absence of work. It stops and keeps its
  workloads until the operator cleans the machine.
- The site manager republishes each node's current view periodically. That keeps the node's action
  fencing current and serves as the site manager's heartbeat. A node reopens its stream when the
  site manager stays silent.
- Nodes take readings on epoch-aligned slots, so readings from every node in one slot describe the
  same moment.

### Cleaning up a withdrawn deployment

```mermaid
sequenceDiagram
  participant N as Hosting node
  participant SM as Site manager
  SM->>N: Node view with teardown intent
  N->>N: Tear down, keep cleanup evidence
  N->>SM: Cleanup evidence
  SM->>SM: Accept only from the placed node
  SM->>SM: Wait for durable removal
  SM->>N: Acknowledgement, deployment leaves the view
  N->>N: Drop the cleanup evidence
```

- A withdrawal reaches the hosting node as teardown intent in its node view, never as absence. The
  node tears the workload down, keeps cleanup evidence for that teardown generation and reports it
  in its status until the site manager acknowledges it.
- The deployment leaves the view only once it's removed, and the node drops acknowledged evidence
  whose teardown the view no longer carries.
- The site manager accepts cleanup evidence only from the node named by the deployment's exact
  placement, and acknowledges it only after the teardown's removal is durable.
- A deployment withdrawn by a forced node removal finalizes without cleanup evidence
  ([removing a node](#removing-a-node)).

### Removing a node

```mermaid
sequenceDiagram
  participant O as Operator
  participant SM as Site manager
  participant N as Removed node
  O->>SM: Remove the node
  SM->>SM: Refuse while deployments are placed on it, unless forced
  SM->>SM: Persist the membership and pin withdrawal
  SM->>N: Close its connections, tell it it's no longer a member
  O->>N: Clean up the machine
```

- Removing a node is an exclusive membership action: through the site manager on a running site,
  or as an administrative action on a stopped site, to recover a site whose manager can't start.
- It refuses while deployments are placed on the node, tearing down included.
- When the operator forces it for a node that isn't connected, it withdraws those deployments and
  the routes they alone serve, and removes those deployments from scheduling rules, in the same
  revision, without their owners' teardown and without cleanup evidence.
- It withdraws the node's membership and identity pin together, and is persist-or-reject
  ([invariants](#invariants)). [Access](access.md#joining-a-node) owns its trust effects.
- Only the removed node cleans up what remains on its machine, using exact site and
  execution-target ownership evidence. The site manager never does.

## Resources

### SiteNode

A node's stable membership in the site, not its health or workloads.

- Removing a node also withdraws its identity pin ([access](access.md#joining-a-node)).

### Site configuration

The site's declared machines, their execution targets, and its settings, authored before the server
starts.

- Offline initialization writes these inputs. It never changes a running site or bypasses deployment
  owners, except through node removal and a target [re-scan](access.md#re-scanning-a-nodes-targets).
- The first initialization can use a folder that holds only [telemetry records](storage.md#telemetry-records).
  It leaves those records in place. The site identity becomes visible only when the complete local
  inputs and manager trust are ready. Retrying an interrupted initialization preserves the records
  and keeps the same identity if the site was already published.
- On a running site, the site manager records membership changes by accepting approved joins
  ([access](access.md#joining-a-node)) and node removals ([removing a node](#removing-a-node)).
  A node's target set changes only through an approved re-scan of that node
  ([access](access.md#re-scanning-a-nodes-targets)).

### Server-local node binding

What tells one server process which declared node it is.

- It selects declared membership. It can't declare membership or become site desired state.

## Components

### Site manager

#### Responsibilities

- Own site identity, membership, topology and runtime configuration, and the reconciled inventory,
  health and maintenance view.
- Record an approved re-scan's replacement durably, before the affected node installs the committed
  projection.
- Own the site-wide console settings: operator choices about how the console behaves for everyone
  on the site, such as whether Get started is hidden. They are desired configuration of the site,
  kept with it and never mixed with observations or history.
- Own the site's optional [Hugging Face token](access.md#secrets). Accept replacement or removal
  through management without changing node views or restarting workloads. The hosting node
  requests it when [preparing an artifact](storage.md#preparing-an-artifact).
- Hold authoritative site intent and owner-controlled management in the process bound to the
  site manager node.
- Request node facts and supported administrative actions from node agents.
- Own the reconciled, node-scoped view of current hardware observations ([machines](machines.md)).
- Receive each node's hardware observations and typed controller status over its node control
  stream.
- Derive each node's liveness from its current incarnation's stream, the site manager node's own
  included.
- Judge observation freshness and status freshness separately, each by its own age.
- Host observability's ingest of node metric buckets ([storage](storage.md)).

#### Boundaries

- Doesn't place or operate workloads. Workload controllers and their node-local reconciliation do.
- Workload controllers, the route manager and the model scheduler keep authority over their own
  configuration records.
- Node observations feed only the current-observation view, admission, liveness and freshness.
  Metric timestamps never set freshness.

#### Interfaces

- Receive: node observations and typed controller status, over the node control stream.
- Provide: node views, view republication and acknowledgements.
- Provide: the reconciled inventory, read by the management API, owner admission and the capacity
  component, instead of node-local transport.
- Receive and provide: the console settings, read by the console and updated by it one setting at a
  time. Updating them never wakes controllers or changes any node's view.

### Node agent

#### Responsibilities

- Consume the node-local infrastructure configuration derived from the site.
- Probe the configured execution-target infrastructure through bounded, read-only capabilities.
- Supply hardware, capacity and health observations and the results of node management to the site
  manager.
- Sample hardware signals and record them through observability's node-local metric forwarder.

#### Boundaries

- Keeps no site membership or topology authority.
- Infrastructure being available doesn't prove that a workload fits, is ready to launch, or is
  realized.
- Never inspects or manages workloads, receives workload instructions, or calls runtime backends.
  Its observations qualify infrastructure but never supply desired state or runtime configuration.
- Keeps no metric history.
- Per-process resource observations stay on the reporting node and carry no product workload
  identity.

### Site manager node

The node that hosts the site manager process.

#### Responsibilities

- Run the model and application deployments placed on it, like every other node, realized only
  from its node view ([distributing node views](#distributing-node-views)).
- Report typed controller status and cleanup evidence, and keep its liveness through its current
  incarnation's node control stream, like any node.
- Hold its own site-issued node identity ([access](access.md#joining-a-node)).

#### Boundaries

- Has no separate head or master role.
- Has no separate connection state. Clients see it as a node like any other, marked as the one that
  runs the site manager.
- It uses the same node-local reconciliation, status and cleanup evidence, action fencing,
  diagnostic reads, serving admission and observations as any node. Only its transport differs: it
  uses in-process adapters for its own node. It always serves its private listener, which
  hosts the join and target re-scan handshakes and the connections of workers that join or
  re-scan later.
- Sharing the site manager's process grants it no extra authority. It reads owner intent only
  through its node view, and owners accept its status, cleanup evidence and readiness through the
  same boundary as any node.

## Invariants

- Each kind of mutable product state has one owner, and each component writes only its own records.
- The running site is authoritative. It accepts declarations and their private values together,
  but keeps them separate. Ordinary reads see only the declarations. Each owner gets the private
  values it needs from the same revision. The [site store](storage.md#site-store) preserves that
  pairing across restarts without taking ownership.
- A persistence failure is reported without rolling back the accepted in-memory change. Such a
  change stays authoritative but can't justify irreversible effects on other nodes until it's
  persisted. Membership changes that are irreversible to another node are the exception: they are
  persist-or-reject, because accepting a join hands the node its identity, removing a node takes
  it away, and replacing a node's targets hands the node a new capability. A failed or uncertain
  write fails the join, the removal or the replacement with nothing accepted, and a removal cuts
  the node's trust only once it's persisted.
- Desired configuration stays apart from observations, progress and history.
- Operations spanning owners go through each owner's acceptance boundary. Creating a deployment with
  its direct-exposure route, and tearing down a deployment with the routes only it serves and its
  place in every scheduling rule, are each all-or-nothing in site authority. A forced node removal
  is the exception ([removing a node](#removing-a-node)).
- Resource identities are portable and independent of runtime-native identities.
- The accepting owner keeps the audit of accepted changes and the status of operations.
- Resetting or deleting a site is an exclusive administrative action on a stopped site, not
  reconciliation or a console capability. Both remove the site's caches on the machine they run on
  ([runtime](runtime.md#workload-cache)), never the storage apps share, which only machine cleanup
  removes ([storage](storage.md#machine-cleanup)).
  - Telemetry alone does not identify a site. Reset and deletion leave records in a folder with no
    initialized site, including when its first initialization was interrupted. After initialization,
    the records are part of the site data removed by a reset or deletion.
  - A reset rotates the site's trust, so its workers are provisioned again
    ([access](access.md#connecting-nodes)).
  - A reset makes a new site: it removes the site's users, sessions and API keys. The replacement
    follows the same authentication rules as a new site
    ([access](access.md#setting-up-the-administrator)).
  - A deletion removes the runtime resources whose ownership evidence names the site, then the
    site's folder.
- Destructive recovery of a stopped site is an exclusive administrative boundary, not reconciliation
  or a console capability. It needs exact ownership evidence before it cleans up infrastructure.
- Freshness is an age on the clock of the process that holds the observation: the site manager ages
  a node's observation from when it received it, and a node ages its own collection from when it
  read it. No node clock sets the site manager's freshness.

## Future direction

- Drain and maintenance operations with impact previews, and protection against disruptive or
  over-capacity actions.
- Multi-machine fleet operations: cross-node inventory and workload attribution.
- Signed updates, rollback, backup and restore, and recovery.
- During a cloud outage, mark remote views as stale and remote controls as unavailable.

## Open decisions

- How the site reloads validated configuration after start, the tooling for it, and changing a
  node's binding.
- High availability for the site manager.

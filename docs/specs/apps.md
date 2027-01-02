# Apps

An application deployment is one deployed catalog app, such as Open WebUI or n8n, running next to
the models. The apps controller owns application deployments. The app proxy lets users reach them.

Code: `backend/core/src/application/` (apps controller).

## Capabilities

- Discover approved catalog apps apart from their deployments.
- Deploy a configured catalog app on a target you choose, on a managed machine, and inspect its
  retained configuration.
- Pause, resume and tear it down. Teardown stays available while paused.
- Set the app's typed parameters, basic or advanced, when you create a deployment. Secret
  parameters, such as an app login, are generated unless you supply them.
- Link the app to an inference route when it declares that dependency, so it uses the site's models
  with its own API key.
- Get an app's own login on by default, where the app offers one, and a warning before deploying an
  app that has none.
- Inspect its lifecycle, readiness, access information, resource use and workload diagnostics.
- Run GPU apps, such as ComfyUI, on Linux with NVIDIA GPUs, and see their GPUs and measured GPU
  memory.
- Keep app data that its deployments on one machine share, until machine cleanup removes it
  ([storage](storage.md#machine-cleanup)).

## Architecture

```mermaid
flowchart TB
  U["App user"] --> ACC["App access"] --> PX["App proxy"]
  IAM["Identity and access manager"] -.->|"access decisions"| PX
  AC["Apps controller"] -.->|"ready workloads"| PX
  PX -->|"allowed traffic"| W["App workload"]
  CAT["Catalog"] -->|"app graph, defaults"| AC
  AC -->|"owner section in node view"| NODE["Hosting node: node-local reconciliation"]
  NODE -->|"status, attributed GPU memory"| AC
  NODE -->|"workload intent"| RB["Runtime backend"]
  RB -->|"starts, stops"| W
  NODE -->|"resource metric history"| OBS["Observability"]
  W -->|"inference base URL"| R["Linked inference route"]
```

- The apps controller owns application deployments: intent, placement, lifecycle, readiness and
  exposure policy.
- The app proxy enforces access policy and forwards allowed traffic to ready workloads.
- The identity and access manager decides who may reach an app ([access](access.md)).
- The hosting node runs the app's workload through its runtime backend and reports its status
  ([sites](sites.md), [runtime](runtime.md)).

### Reaching an app

```mermaid
sequenceDiagram
  participant U as App user
  participant PX as App proxy
  participant IAM as Identity and access
  participant AC as Apps controller
  participant W as App workload
  AC->>PX: Ready workloads
  U->>PX: Request via app access
  PX->>IAM: Access decision
  IAM->>PX: Decision
  alt Allowed and ready
    PX->>W: Forward traffic
  else Otherwise
    PX->>U: Not forwarded
  end
```

- App access is the user-facing entry point, distinct from private workload endpoints.
- The proxy enforces identity and access decisions, with the same Dotcore sign-in as the console.
  It never trusts or forwards an identity the caller asserts. Which credentials never reach an app
  is in [security](security.md#invariants).
- The proxy forwards allowed traffic only to workloads the controller reports ready.

### Linking a route

```mermaid
flowchart TB
  G["App graph declares the route input"] --> AD["App deployment"]
  AD -->|"link by route identity"| R["Inference route"]
  AD -.->|"retained link blocks deleting"| R
  R -->|"change affecting the launch"| AC["Apps controller"]
  AC -->|"reconciles the dependent launch"| AD
  AD -->|"linked route unknown"| FAIL["Deployment fails, typed, no substitute route"]
```

- An app links a route only when its immutable graph declares the matching input.
- The link keeps the route's stable identity, never a copied callable name, so renaming the route
  doesn't break it.
- Creating or launching an app never waits on route availability or enabled state. A linked route
  that's unknown fails that deployment, typed. Dotcore never substitutes another route.
- When a change keeps the route's identity but affects the app's launch, the controller reconciles
  the dependent launch.
- A retained app route link blocks deleting the route. Not every app links a route.

### Recording resource use

```mermaid
flowchart LR
  RB["Runtime backend"] -->|"group resource use"| HN["Hosting node"]
  HC["Node GPU memory per collection"] --> HN
  HN -->|"CPU, memory, GPU memory per service"| MH["Metric history"]
```

- The hosting node records each app service's CPU use, host memory and GPU memory as metric history.
  It attributes the runtime's resource observation of the deployment's group, and the node's GPU
  memory, on each hardware collection.

## Resources

### Application deployment

What an application deployment keeps from creation:

- A stable node placement, one site-owned execution target identity, and its concrete platform with
  its configured GPU set.
- The exact, immutable launch identity of each service.
- The resolved typed parameters: catalog defaults, then operator overrides at creation, projected
  into service configuration. A disabled parameter keeps no value and gets no generated secret
  ([catalog](catalog.md#app-graph)).
- Its secret parameters: generated at creation unless you supply them, and fixed from then on.
  Redeploy to change one. A secret binding hands a service the value in plain form, or as a
  password hash computed once at creation. The hosting node also gets the original value to
  filter logs and failures, even when the service gets only the hash. Both forms stay in the
  deployment's [private values](access.md#secrets).
- The inference base URL at which the hosting node reaches the site manager, composed at creation.
- Its own API key for inference when the app declares that dependency, generated at creation and
  handed to its services like a secret parameter ([access](access.md#credentials)).
- Its own published URL and a site-unique published host port, allocated at creation. The port
  belongs to the deployment, not to its snapshot or launch plan.
- Any optional route link.

### App storage

- A storage placement says whose data a storage binding holds: this deployment's own, or shared by
  the app (every deployment of the app on a node). It is not where a deployment runs.
- A storage binding declares its allowed storage placements in order, and the first is the default.
  An app binding may allow this deployment, shared by the app, or both. You pick one storage
  placement per binding at creation. It is fixed: redeploy to change it.
- The apps controller owns the attachments and their storage placement, never their content.
- Teardown deletes the deployment's own data. Storage shared by the app on a node outlives
  teardown. Only machine cleanup removes it, once unused ([storage](storage.md#machine-cleanup)).
- App content belongs to you and the app.

## Components

### Apps controller

#### Responsibilities

- Own application deployment intent, placement, lifecycle, reconciliation, readiness, exposure
  policy and status.
- Own app configuration resolution and endpoint projection, including the site inference base URL
  and optional route links.
- Own typed app parameter resolution, including generating secret parameters at creation.
- Turn on an app's own login by default where the app offers one, except on a development site
  running without authentication. This development exception is separate from the site authentication
  policy: disabling authentication on a release site doesn't turn off an app's login. The console and
  `dotc` warn before you deploy an app that has no login of its own.
- Answer an advisory read of the application targets that can run an app now, best first
  ([recommendations](recommendations.md#proposing-an-app)).
- Keep the target's GPU set in the snapshot at creation and pass that whole set to every unit at
  each launch.
- Before compiling any launch, recheck the kept GPU set against the target's current configured
  devices, and fail the deployment as incompatible when they differ.
- Ask the artifact manager to prepare service images only for targets whose runtime needs them
  physically present.
- Fail a deployment whose image fails to build or doesn't match its pinned identity, with the cause
  and the build output, and don't prepare it again until it is paused and resumed or deployed
  again. A node that can't prepare images yet, such as while its container daemon is unreachable,
  retries on each pass.
- Project each unit's GPU memory, as attributed by the hosting node, from that node's current status
  at read time, never from retained state. A unit without current status or attribution reads as
  unavailable ([machines](machines.md#attributing-memory-to-deployments)).
- On a virtualized runtime, treat the deployment as ready once its group runs with an assigned
  endpoint, with no probe, since nothing it runs serves.
- Fail a deployment whose units stop on their own, or restart them, by the crash rule
  ([runtime](runtime.md#handling-a-workload-that-stops)).

#### Boundaries

- Never owns app content, only the attachments and their storage placement.
- Never waits on route availability or substitutes another route.
- Doesn't enforce access. The app proxy forwards traffic and the identity and access manager
  decides.

### App proxy

#### Responsibilities

- Enforce app access policy and forward allowed traffic to controller-ready workloads.

#### Boundaries

- Holds derived serving state only: no deployment intent, status or authoritative readiness.
- Isn't the identity provider. The identity and access manager decides ([access](access.md)).

## Invariants

- Administrator-supplied images stay distinct from verified catalog apps.

## Future direction

- Protected app access and explicit administrator custom images.
- Named storage locations declared per machine, which add choices to a binding's placements.
- Multiple approved apps with versions, configuration, updates, rollback, removal and app data
  policy.
- Staged updates and rollback under a mature version policy.
- Replacing an app's API key without redeploying it.

## Open decisions

- How the app proxy gives each app its own address on a network without DNS.
- How webhooks and an app's own API get through the app proxy without a browser session, such as with
  API tokens, and what a caller that can't send a token does.
- App access topology, identity forwarding and federation, provisioning and role mapping.
- App data retention, identity integration and lifecycle policy.

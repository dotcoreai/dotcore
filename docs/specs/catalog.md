# Catalog

The catalog holds the immutable declarations Dotcore can deploy: models, apps, engine releases and
the engine lines that group them, hardware classes, upstream model templates and model
recommendations. The artifact manager owns the declarations and their lifecycle. Each engine release
declares its context behavior, which the artifact manager validates and resolution, launch checks
and the capacity component read. Engine adapters own what engine-specific payloads mean.

Code: `backend/catalog/` (declarations, validation, sizing), `catalog/` (the master catalog).

## Capabilities

- Discover catalog models with their compatible profiles, artifacts, capabilities and launch
  requirements.
- Serve local models through catalog-selected engine profiles, such as llama.cpp, vLLM, ninfer, Strata
  and Basalt. You pick a profile, not an engine build. You may also pick another live release of the
  configuration's engine line, to try an alternative version: its default, its candidate or any
  pinned release, another configuration's pin included, when the model fits it. A deprecated model
  that pins a release runs only that release.
- Tell models you can discover or acquire from models you can deploy.
- Set the same context parameters on every engine: context per request and parallel requests, with
  engine defaults, and a total context that follows them unless you set it. In full GPU the engine
  sizes itself and the total context is its answer, not an input ([models](models.md#memory-modes)).
- Deploy any configuration, sized or not. Sizing adds estimates, fit and by-context launches; it is
  never needed to load or to run.
- See catalog estimates per hardware class for a scenario you choose.
- Compare models by the Dotcore Bench Intelligence Score, and see each model's and each app's
  upstream licence with a link to its terms.
- Keep a model that newer ones have overtaken deployable but out of the default listings, marked
  deprecated.
- Add your own entries through a site or development catalog.

## Architecture

```mermaid
flowchart TB
  subgraph Layers["Catalog layers"]
    MC["Master catalog"]
    SC["Site and development catalogs"]
  end
  AM["Artifact manager: declarations"]
  EA["Engine adapters"]
  RES["Model deployment resolution"]
  APPS["Application deployments"]
  CAP["Capacity component"]
  SC -->|"adds unique identities"| MC
  Layers -->|"declarations"| AM
  AM -->|"engine payloads to validate"| EA
  AM -->|"models, profiles, sizing, recommendations"| RES
  AM -->|"app graphs"| APPS
  RES -->|"sizing estimates"| CAP
```

- The artifact manager owns the immutable catalog declarations of the master, site and development
  catalogs ([storage](storage.md)).
- Engine adapters validate each engine's payloads and map parameters onto engine flags. The
  artifact manager never interprets them ([runtime](runtime.md)).
- Resolution, launch checks and the capacity component read each engine release's context behavior
  instead of holding engine rules of their own ([models](models.md), [machines](machines.md)).
- Model deployment resolution builds a deployment's configuration from the declarations and sends
  sizing estimates to the capacity component ([models](models.md), [machines](machines.md)).
- Apps take their service graphs from the declarations ([apps](apps.md)).

```mermaid
flowchart LR
  M["Model"] --> C["Model-local engine configuration"]
  C --> P["Model profiles"]
  C --> L["Engine line"]
  C --> HS["Hardware support and sizing"]
  L --> ER["Engine release"]
  ER --> A["Engine artifacts"]
  HS --> HC["Hardware class"]
  REC["Model recommendation"] --> P & HC
  APP["App"] --> G["App graph"]
```

- A model has one model-local engine configuration per engine it runs on: its launch recipe there.
- An engine release declares one version of an engine, its upstream date, the parameters it exposes
  and its context behavior. Engine artifacts are its runnable builds.
- An engine line groups the releases of one engine that configurations run, each with its role. A
  configuration names a line and runs its default, or a release of the line it pins.
- A configuration runs whichever artifact of its resolved release matches the target; a build
  limited to some hardware says so in its artifact selectors.
- A hardware class names a kind of hardware. Hardware support holds a configuration's memory
  minimums and sizing constants for one class.
- An app declares a graph of services and requirements.

### Validating a catalog

```mermaid
flowchart LR
  CAT["Catalog declarations"] --> AM["Artifact manager: engine-neutral checks"]
  AM -->|"engine payload"| V["Selected engine's typed declaration validator"]
  V -->|"accept or reject"| AM
  AM -->|"accepted"| OK["Immutable declarations"]
  AM -->|"rejected"| NO["Catalog rejected"]
  RC["Repository catalog checks"] -->|"linear sizing, own-repository sources"| MC["Master catalog"]
```

The artifact manager validates engine-neutral structure, including hardware class references, and
calls the selected engine's typed declaration validator. It never interprets engine payloads or
option effects itself.

- Option kinds may fix engine-neutral parameter shapes and constraints across options. Engine
  adapters own their effects.
- A configuration's thinking declaration is rejected by its engine's validator when that engine's
  writer can't carry it.
- Selectors that overlap without strict nesting are rejected, among one engine release's artifacts
  and among one configuration's supported hardware classes, and among the supported hardware
  classes of all the configurations one profile names, which never share a class.
- The configurations one profile names share their engine line and pinned release, request kinds,
  input modalities, thinking declaration, maximum context, full GPU context per request default,
  execution capabilities, and option schemas and defaults. Only how the engine realizes an option
  may differ. The profile's defaults
  over each configuration's engine defaults are identical on every parameter they share, so the
  profile reads the same on every target. One configuration may still exclude a parameter the others
  carry with a default, when that parameter makes no sense on its hardware, such as keeping context
  in host memory where the accelerator already shares it; an exclusion never stands in for a default
  that differs. That parameter's default joins a deployment only once its target picks a
  configuration that carries it. The profile's default binding exists in every one, and a binding
  they share names the same artifacts.
- Each engine release belongs to exactly one engine line. The releases of a line share their engine
  and the type, unit and memory pool of each parameter they share; they may differ in bounds,
  defaults, descriptions, groups, context behavior and added parameters. A retired name has no
  release.
- A configuration is checked against every release it can resolve to: its line's default and
  candidate, and its own pin. Each of them has an artifact for every hardware class it supports. A
  model is also checked against each other pin of its lines, the same way; a pin it fails is
  neither offered nor run, and naming it says why. A profile value or an exclusion naming a
  parameter only some of them declare applies where it is declared.
- A pinned release is pinned by a configuration, and a configuration pins only a pinned release of
  its line. A same-sizing pair names two releases of the line; a configuration pinned to the release
  it shares sizing with is among its exceptions.
- Every engine release declares its context behavior. A host cache it names must be one of its
  host-memory integer parameters, and a configuration may not exclude that parameter.
- Every engine release declares its upstream date: the UTC calendar date of the upstream commit it
  pins, the tag's commit for a tagged release, so every engine is dated by one rule whatever its
  version looks like. A release without a valid date is refused.
- Every sizing evidence mark and same-sizing entry declares a calendar date, and is refused without
  a valid one.
- A configuration may exclude release parameters, never a shared engine parameter. Its profiles and
  sizing may name only the parameters it keeps. Exclusions apply before the other checks; engine
  adapters decide which exclusions an engine path requires.
- A configuration loads without sizing on every engine. Each engine parameter a profile omits that
  has no engine release default must be one the release lists as supplied only by sizing, which
  must be a memory size without a default that no profile defaults. A binding sized on a hardware class must
  derive each such parameter there.
- Sizing equations must be linear in the context setting used for fit, with other inputs fixed.
  For packs with no total context this is the request limit. Their loaded peak estimate applies
  only to the release measured, not automatically to a new default or another linked release.
- Repository checks reject a non-empty literal bound to a credential-like variable name in the
  master catalog; such values come from secret parameters.
- Repository checks keep the master catalog pointing only at Dotcore's own repository. The backend
  accepts any locked source in site and development catalogs.

## Resources

### Catalog layers

- The master catalog is the platform's own. Site and development catalogs may add unique
  identities, but never shadow or change master records.

### Model

- Declares a maximum context, a property of its weights. A model-local engine configuration may
  declare a lower one when its engine can't serve the model's. Resolution enforces the lower of the
  two at deploy time. Engine limits stay separate, as engine parameter bounds.
- Where the engine needs a request limit in full GPU, a configuration may declare a default
  context per request within its maximum and the release's range. It never sets a total.
- Declares its options, each with a one-line summary for newcomers, a description with the detail
  and the same basic, advanced or hidden visibility as engine parameters.
- May carry an intelligence score and the upstream licence with a link to its terms. Both are display
  metadata, outside the model's release identity and deployment snapshots. The licence is not a
  compliance assessment.
  Dotcore's internal evaluation project produces the scores. The catalog does not calculate them.
- May be marked deprecated when a newer catalog model overtakes it at its size. It stays in the
  catalog, resolves by name and deploys, and its deployments keep running. The marker is outside the
  model's release identity and deployment snapshots, and clients read it from the live catalog.
  Default listings hide the model, recommendations never name it, and it needs no sizing work and
  no sampling on newer engine releases. A site or development catalog may mark its own models, and
  no layer changes a master model's marker.

### Model-local engine configuration

- Names its engine line, and a pinned release of that line when it can't run the default, the
  inference request kinds it serves, its sizing and its hardware support. A pin carries the
  condition for removing it.
- May exclude release parameters its launch recipe can't use. Profiles, sizing, previews and
  deployments see only the rest: the configuration's engine parameters.
- Declares how its model's thinking is controlled when the model thinks: its thinking declaration.
  It is either effort levels or an on and off switch:
  - Effort levels name each level the model has by a well-known level other than `none`, with the
    template's own value for it, from weakest to strongest and each at most once. They may add the
    template's value that turns thinking off; without one, the model can't turn thinking off.
  - An on and off switch is for models that only turn thinking on or off.
- The declaration comes from the model's chat template and holds for every artifact binding of the
  configuration. Only a template whose thinking follows the common template settings, an on and off
  switch and an effort value, can be declared; a model whose template controls thinking another way
  stays undeclared.
- Deployments keep the declaration in their snapshot
  ([models](models.md#deployment-snapshot)). How a request's level becomes one the model has, and
  what an undeclared configuration gets, is in [inference](inference.md#choosing-a-thinking-effort).
- Engine-specific configuration, and the resolved engine state of deployments, stay typed,
  engine-owned payloads inside engine-neutral catalog and deployment wrappers.

### Model profile

A preset of defaults and parameter visibility overrides for one or more engine configurations of
one model.

- Supplies defaults, never ongoing deployment authority.
- Supplies no default for total context or context per request.
- May override the default and the visibility of its configurations' engine parameters, naming
  only parameters every one of them keeps. It may hide total context, context per request and
  parallel requests, never make them advanced.
- Carries no platform. The hardware class follows from the exact placement, so one profile serves
  every hardware class its configurations support.
- Names several configurations when one launch recipe needs a different build or setting per kind
  of hardware. They are variants of one recipe, and resolution picks one per target
  ([models](models.md#resolving-a-deployment)). Its defaults are the same on every target; only
  the configuration picked changes.

### Engine release

- Declares the shared engine parameters (total context, context per request, parallel requests),
  all basic, with a default on context per request and parallel requests and none on total context.
  Each release sets its own bounds, defaults and descriptions. A bound the engine doesn't have
  stays undeclared, so a parameter may have no maximum.
- May declare parameter defaults within their bounds. A default on a parameter that sizing derives
  is rejected.
- Gives every engine parameter, app parameter and plain parameter group a one-line summary for
  newcomers; the description holds the detail. A switched group takes its switch parameter's.
- Defines every engine parameter and its shape. A configuration only narrows that set, never adds
  or redefines a parameter; a profile presets values and visibility.
- Declares its context behavior; a deployment snapshot keeps the release's schema, context behavior
  included. The pool is either:
  - shared by requests: it says what a total context above the derived total does (keeps prompt
    prefixes or goes unused), what a full pool does (active requests fail, requests are
    recomputed, or requests swap to host memory), and optionally the host cache parameter that
    changes what a full pool does while it's above 0;
  - one fixed share of context per request for each parallel request, so the total is always the
    derived total.
- Each context behavior answer is verified against the engine at the pinned version, or against
  the wrapper and adapter where upstream isn't public.
- May list the memory sizes only sizing supplies: integer parameters in bytes, MiB or GiB with no
  default, which no profile defaults. Sizing derives them when it exists. In full GPU they stay
  unset: the engine picks its own value, or the engine adapter uses a rule that needs no sizing.
  Each list entry is verified like a context behavior answer.
- May mark an integer parameter in bytes, MiB or GiB with the sizing estimate it feeds, accelerator
  or host (its memory pool). The mark lets clients show it as a memory size; placement doesn't rely
  on it. Where a configuration gives it, a memory parameter's declared estimate never decreases as
  its value grows. Where a configuration gives it on a class that can be unified, the accelerator
  and host estimates together never decrease either, since one pool holds both. Apps may not declare a memory pool.

### Engine line

- Names the releases of one engine and their roles: one default, at most one candidate under
  evaluation that nothing runs by default, the releases configurations pin, and retired names whose
  release is gone, kept so older sizing marks still resolve.
- May say that two of its releases hold memory the same way, except for named configurations, with
  the date of the check that showed it.
- Offers a deprecated model's pinned configuration only that pin, in validation and at deploy, so
  a bump never tests it on a newer release. An unpinned deprecated configuration follows each new
  default without being sampled, and is pinned on the current default only when a candidate fails
  catalog validation for it. A deployment that resolved another release keeps it.
- A bump adds a release as the candidate, then promotes it to the default. A parameter that changes
  type, unit or meaning starts a new line.

### Hardware class

- Its selector matches a target's concrete platform and observed facts. Resolution chooses among the
  matches ([models](models.md#resolving-a-deployment)).
- A class can be unified when its selector can match a GPU with unified memory.
- Its selector may name exact GPU models, matching a target only when every GPU the target uses
  reports one. Engine artifact selectors can't.
- The master catalog's classes form one hierarchy: any two nest one in the other or match no target
  in common. The class read gives each class's parent, the narrowest master class wider than it, so
  clients show the hierarchy without comparing selectors.

### Sizing

- Optional. Declared per configuration, hardware class and binding. Resolution derives the engine
  parameter values the caller omitted, and advisory estimates for GPU and host memory.
- A class or binding is sized exactly when a sizing evidence mark covers it. A class's mark covers
  all its bindings and a binding's own mark overrides it. Constants no mark covers are rejected.
- A mark states how well the sizing is established: rough (copied, derived or unclear) or fitted
  (measured on that class), the date its constants were last established, and the engine release
  the configuration ran then: a name of the configuration's engine line, retired names included.
  Marks stay private with the constants, except for what the catalog support read answers below.
- Two releases share sizing when they are the same one, or a same-sizing entry that doesn't except
  the configuration links them.
- A configuration with a mark is **sized on a release** that shares sizing with the one it runs by
  default or with the mark's. It has the mark's level there and is not sized on any other release,
  where the constants still estimate. This one answer holds for operators, maintainers and the
  sizing work alike. Only the catalog support read gives the mark's release and date.
- For a shared pool controlled only by a request cap, the mark must name the exact release.
  Neither a new default nor a same-sizing link establishes how that release backs the pool.
- Maintainers see sizing per profile on a hardware class: the sizing of the profile's default
  binding on its configuration there. Profiles are the only source of these rows, so a binding no
  profile defaults to has none.
- Equations and constants never leave the server.
- The status is readable per configuration, hardware class and binding, without a site
  ([models](models.md#advisory-reads)).
- A deprecated model's profiles keep their sizing status but are never sizing work.
- Sizing work follows one order, which the server computes: not sized, then rough. Fitted is no
  work on a qualified release. Within a step: the best recommendation position, then the
  model's intelligence, a model with no score first, then the model, profile and class identifiers.
- A promotion carries sizing forward through same-sizing links. Pin configurations that fail
  the sample or need exact-release qualification until their new release is qualified.
- The catalog support read lists, for each live release, the profiles on a hardware class that run
  it: those pinned to it, or not pinned elsewhere when it is the default. A candidate lists none
  until it is promoted or pinned.
- A binding with no mark is not sized. Its configuration still deploys, and it is never recommended
  ([recommendations](recommendations.md)). Sizing is added later as evidence arrives.
- On a class that can be unified, the accelerator and resolved host estimates together cover the
  workload's peak total memory use ([machines](machines.md#memory-pool)), its engine's own process
  memory included.
- A fitted mark on a class that can be unified comes from records that read the total
  memory use at the sized values, with the two estimates together at or above it.
- Sizing produces estimates only. The capacity component turns them into demands and verdicts
  ([machines](machines.md)).

### Model recommendation

Per hardware class and use case, a priority-ordered list of model profiles. Its rules and validation
are on the [recommendations](recommendations.md) page.

### App graph

- Carries the app's portable artifact, configuration, storage, secret, dependency, readiness and
  endpoint requirements, and its typed deployment parameters, shown as basic or advanced, never
  hidden.
- May name the use cases it serves and the accelerator vendors it prefers
  ([recommendations](recommendations.md#app-use-case)).
- May carry the upstream licence with a link to its terms, like a model. It is display metadata,
  never part of the app's identity, and not a compliance assessment.
- A parameter may be enabled by a boolean parameter of the same graph, or by the switch of its
  group. A disabled parameter keeps no value, and its bindings never reach the service, not even
  as an empty value.
- Engine releases and apps declare the storage they need. Each storage binding lists its allowed
  storage placements in order, the first being the default. An app binding may allow this
  deployment or shared by the app ([apps](apps.md#app-storage)). An engine binding allows exactly
  one. Deployments keep that declaration and the chosen storage placement
  ([runtime](runtime.md)).

## Components

### Artifact manager (catalog role)

The artifact manager also owns artifact bytes ([storage](storage.md)).

#### Responsibilities

- Own the immutable catalog declarations and their lifecycle.
- Own the typed parameter definition that engine releases and apps share: its basic, advanced or
  hidden visibility and its types (boolean, integer, text, string enum and secret). Apps use any
  type. Engines use boolean, integer and secret. An integer has a minimum and an optional maximum.
  A text parameter may declare a format, such as an email address, that its values must have.
- Own the parameter groups of that definition, which present related parameters together. Apps and
  engines declare groups. Only apps declare conditions: a parameter enabled by a boolean parameter
  or by its group's switch.
- Validate catalogs as described above, context behavior included.

#### Boundaries

- Never interprets engine payloads or option effects. Engine adapters do.

## Invariants

- Catalog declarations are immutable. Deployments keep what they resolved
  ([models](models.md#deployment-snapshot)).
- Scores, licences and the deprecated marker never affect admission, placement or fit.
  Recommendations follow the same rule ([recommendations](recommendations.md#invariants)).
- Each parameter restriction (length bounds, ranges, accepted values) of an app, an engine release
  or a model comes from what that app, engine or model requires, verified at the pinned version.
  A limit the engine doesn't have is not declared, and nothing substitutes a cap for it.
- The one product floor is Dotcore's context floor of 512 tokens: no engine serves a useful
  request below it, so every engine release's total context and context per request start at it
  or at the engine's own higher minimum.
- How an engine uses total context comes only from its release's context behavior. Resolution,
  launch checks and the capacity component read it and hold no engine rule of their own; engine
  adapters keep only their engine's glue, such as flag mapping, pool sizing in bytes and launch
  limits no shared answer covers.

## Future direction

- Custom model import: your own model sources, with checks on provenance, integrity, format
  compatibility and capacity. No training or weight editing.
- AMD GPUs on Linux, through catalog-selected ROCm engine builds.
- Distributed vLLM profiles across machines, where measured needs justify their cost.
- Qualification evidence for each supported local profile.

## Open decisions

- App and artifact signing, supply-chain and acquisition policy.
- Which model and hardware profiles are supported, and the evidence needed to qualify them.
- Where an engine's own process memory on unified memory is declared: in each configuration's host
  estimate or once per engine release.

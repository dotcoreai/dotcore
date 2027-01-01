# Dotcore agentic instructions

## About Dotcore

Dotcore runs AI on hardware people own. It loads models, fits them to each machine's memory, and
serves them behind one OpenAI-compatible endpoint. A site groups one or more machines; apps such as
Open WebUI run next to the models.

## Repository map

Each area's `AGENTS.md` owns the rules for its code, commands and artifacts. Read it before working
there, and read every relevant one when work crosses areas. A rule lives in one file; others point
to it instead of repeating it. This file owns the repository-wide rules and the glossary.

- `backend/`: Rust server and the `dotc` CLI. [`backend/AGENTS.md`](backend/AGENTS.md)
- `frontend/`: the console, a React app. [`frontend/AGENTS.md`](frontend/AGENTS.md)
- `proto/`: the API contracts between the backend, the console and `dotc`.
  [`proto/AGENTS.md`](proto/AGENTS.md)
- `catalog/`: the models, engines, apps and hardware classes Dotcore can deploy.
  [`catalog/AGENTS.md`](catalog/AGENTS.md)
- `apps/`: app images. [`apps/AGENTS.md`](apps/AGENTS.md) owns the rules for app and engine
  images and their folder docs.
- `engines/`: inference engine builds. [`engines/AGENTS.md`](engines/AGENTS.md) says where
  engine rules live.
- `nix/`: packaging and builds, including the image derivations. [`nix/AGENTS.md`](nix/AGENTS.md)
- `installer/`: the guided host installer. [`installer/AGENTS.md`](installer/AGENTS.md)
- `dev/`: the development stack, workspace environment, development site, remote hosts and
  cluster. [`dev/AGENTS.md`](dev/AGENTS.md)
- `ci/`: the recipes CI runs (`just ci::check`). The workflows live in `.github/workflows/`;
  [`.github/AGENTS.md`](.github/AGENTS.md) owns their rules.
- `docs/`: the user guides, the development guides and the product and architecture specs.
  [`docs/README.md`](docs/README.md) lists them and [`docs/AGENTS.md`](docs/AGENTS.md) says which
  one holds what.
- `utils/`: standalone tools with no build integration; each has its own README.

The backend and frontend `AGENTS.md` files start with a code map of their folders. In a code map,
each line gives a folder's path and its responsibility in a few words. List a file only when it
really matters, and add no asides; a pointer to a section of the same file is fine. Update the map
in the same change that adds, removes or renames a folder it lists.

## Skills and instruction ownership

Read the relevant skills in `.agents/skills/` (linked from `.claude/skills/`). Update this map
when adding, removing or changing a skill's responsibilities.

### Models and engines

- `add-model`: add or update models and weight variants, verify sources and smoke-test them.
- `model-sizing`: estimate, measure, fit and verify memory equations. Sizing is separate from
  adding a model or promoting an engine.
- `bump-engines`: integrate an engine, test a candidate or qualify it for a separate promotion.

### Applications and images

- `add-app`: package a new app or engine image and, for apps, declare and test the deployment.
- `bump-apps`: check for app updates and qualify upgrades through live deployments.

### Shared operations

- `hardware-runs`: use before real hardware work, local or remote. It owns scheduling, safe
  execution, evidence collection and reporting gaps in measurements.
- `nightly-run`: plan and coordinate approved overnight work using the individual workflows.
- `fix-bumps`: triage and fix failing Dependabot updates.

### Where guidance belongs

- Keep repository-wide rules and routing here. Put rules that apply across workflows in the
  owning area's `AGENTS.md`, including engine-specific checks in `engines/<engine>/AGENTS.md`.
- Put what to prove and how to judge it in the workflow skill. Put shared procedures in the
  skill that runs them. Scope reporting requirements to the work that needs them.
- For detail needed only in some cases, link a reference beside the owning skill and say when
  to read it.

## Nix, just, dotcore and dotc

- Nix builds everything: the Dotcore package, each engine's native package, every app and engine
  Docker image, and the dev shell. Master catalog entries name flake packages, and each node builds
  the ones it runs for its own system. [`nix/AGENTS.md`](nix/AGENTS.md) owns everything about Nix:
  packaging, the flake, image derivations and the master catalog build.
- `just` runs every developer workflow, inside the Nix dev shell that direnv loads. Call recipes by
  their module path (`just dev::site-init`, `just backend::test`), the form shells complete, and
  discover them with `just --list <module>` or `just --list --list-submodules` from the root. Use
  named recipes rather than running workflow files directly.
- `dotcore` is the app's entry point: it runs the server, the console and the models on a machine.
- `dotc` is Dotcore's command-line tool. It sets up sites and machines, manages model and app
  deployments, starts coding agents and runs one-off development workloads; `dotcore` uses it to run
  the server. Use it, and `dotc <command> --help`, to inspect or change a site rather than the
  console or the site's files.
- Run `dotc --skill` before your first `dotc` command in a session, and `dotc <group> --skill`
  before using a group it marks with a guide. They print the commands and conventions for the
  `dotc` in your shell, such as script output and naming deployments.

## Safety

- This repository is public. Never commit personal names, real machine or host names, non-local
  IP addresses, credentials, or links to private documents. Examples use made-up names (`gpu1`,
  `example.ts.net`) and local or documentation addresses (`127.0.0.1`, `192.0.2.10`).
- Development tooling may pull public artifacts without separate approval: `docker pull`, `docker
  build`, gated test harnesses, and image recipes such as `just apps::<app>::image-load`,
  `image-lock` and `image-test` may fetch images and packages from public registries. Ask before
  pushing images, logging in to a registry, using private credentials, or changing any external
  service.
- An extra workspace's own development stack, site and remote footprint are the agent's sandbox:
  [dev/AGENTS.md](dev/AGENTS.md#workspace-sandbox) says what agents may do there without asking.

## Product and architecture

- The product and architecture specs (`docs/specs/`) hold the product intent and the target
  architecture. They don't describe current implementation status.
- Dotcore has no deployments to stay compatible with. Align decisions with the specs and the
  future design, not with existing code, unless there is a concrete need. Don't add compatibility
  code or raise compatibility as a risk.
- If a request conflicts with a spec, name the affected decision, propose the spec change, and ask
  for a brief confirmation. Don't refuse, and don't change the decision silently.
- A technical plan selects or changes design, architecture, ownership boundaries, protocols,
  topology, milestones or capability placement. Task lists, runbooks, investigation steps and
  status summaries are not technical plans.
- After writing or materially revising a technical plan, request an architecture review. Before
  implementing it, report its effects on the facts above and the document updates it needs.
- [`docs/specs/AGENTS.md`](docs/specs/AGENTS.md) says when a change updates a spec page.

## Development

- Dotcore has few users. Build for that scale. Make automation do the requested work when it ships.
  Don't add preview-only workflows, rollout switches, approval stages or custom infrastructure unless
  a concrete risk requires them. Prefer the existing tools and normal PR review. Keep protections
  against data loss, credential exposure and unauthorized writes.

- Read [`dev/AGENTS.md`](dev/AGENTS.md) before any development work: running the stack, the
  development site, tests, remote hosts or the cluster.
- Do the smallest work that answers the question. Run independent work in parallel. Wait for
  events with a deadline. When late, investigate and act. Fix small avoidable delays or record
  follow-up work.
- Give every repeatable developer workflow a recipe in the folder where developers do it, with a
  one-line doc comment saying what it does for the person running it. Docs name that recipe, not
  the command it runs; a one-off lookup, such as reading an upstream release's digest, can be
  written out as is.
- Automated qualification agents invoke their documented `dotc` and harness commands directly
  instead of human convenience recipes.
- Iterate with the smallest checks that exercise the affected behavior. Use `just --list <module>`
  to find focused recipes.
- Run the owning area's documented gates before completing work. `just check` is the repository-wide
  completion gate. Run it after focused checks pass, not alongside them.
- If a completion check fails, use focused checks to diagnose and fix the failure. Run the affected
  suites before repeating the completion check.
- Each area's `ci-check` recipe runs its gates without changing files, and `just ci::check` runs
  them all, as CI does. An area that adds a `check` recipe adds a `ci-check` and joins
  `ci::check`.

## Platform scope

- For plans and implementations affecting artifacts, packaging, native dependencies, runtime
  integration or tests, cover x86_64 and arm64 Linux and arm64 macOS unless the scope is
  explicitly narrowed.
- On macOS nodes, cover darwin/arm64 native runtime model targets and linux/arm64 Docker Desktop
  application targets.
- A host runs builds for its own architecture only. Build and run there; for the other
  architecture, evaluate and exercise contracts and fixtures. Never claim an unexecuted build
  passed.

## Code

- Add code when something uses it, not for a hypothetical or future use unless asked; delete it
  when that use goes away.
- When a review finding goes against a recorded decision, point to the decision instead of adding
  code around it.
- Organize code top-down for readers: the primary or public API first, then its direct
  dependencies, then supporting types and helpers. Keep related definitions together and don't
  interleave unrelated ones.
- Doc comments describe the concept and its responsibility in domain terms, at the abstraction
  level of the code they document. They don't name details owned elsewhere: CLI commands and
  flags, environment variables, other components' interfaces, literal example values, or exact
  output and error strings. Those go stale silently.
- Inline comments may name such a detail when it is the reason the code is written that way.
- When a change edits a doc comment, bring the whole comment in line with these rules.
- Code that exists only until a condition holds carries a `CHECK` comment, in the file's comment
  syntax, so it can be found and revisited:
  `CHECK(<what to watch>): <condition> -> <action>`. What to watch is something one can look up: a
  pull request, issue or release link, an image tag, a version, a date. For example:
  `CHECK(https://github.com/org/repo/pull/123): in a stable release -> drop this workaround`.
  - `TODO` and `FIXME` stay for work that waits on nothing.
  - Remove the comment in the change that does its action.
  - List them with `rg -n '(#|//) CHECK\('`.

## Tests

- Grow the tests and end-to-end checks that already exist before adding a new one. Delete a
  throwaway script or fake once its experiment is done.
- Make timing policies configurable or clock-controlled, so tests use the smallest meaningful
  delays, retry intervals and expiry windows without changing production defaults. Keep one timing
  policy per area, not a knob per timer. Prefer a controlled clock when elapsed time is the
  behavior under test, but keep meaningful real-process timing coverage.
- Keep behavior timing separate from test deadlines: behavior stays fast, deadlines leave room for
  CPU, memory and resource contention. Correctness never depends on scheduling speed.
- Wait on observable conditions, acknowledgments or explicit gates, never fixed sleeps. Prefer
  notifications; otherwise poll with a short delay until a bounded deadline and report the last
  observed state.
- Wait loops observe progress; they don't retry failed tests or repeat mutations. A negative
  assertion first establishes that the action was processed. Keep exact assertions, visible
  failures and bounded cleanup.

## Documentation

- Write every document, README and `AGENTS.md` in plain English: short sentences, bullets and
  outlines over paragraphs, no jargon or internal shorthand.
- Order every document, and a folder's documents, from overview to detail (progressive
  disclosure). Open with what it is and the shortest path to using or understanding it; each
  section then adds one level of detail, so a reader can stop at any point with a correct picture.
  Put the common case before the exception.
- A document is enough to start, not a reference or a changelog. Say what a task is and which
  command or console screen does it, then point to `--help`, `just --list`, the code or another
  page for the rest. Don't list every command, option or limit, and don't copy flag lists,
  defaults, prompts or step-by-step screens; they go stale.
- People scan user docs; they don't read them through. Compare options in a table, and group the
  rest under short labelled lists. A heading names the thing ("Memory modes"), not an action
  ("Choose a memory mode"). Leave out maintainer facts a user can't act on, such as release pins and
  build details, and internal terms the console doesn't use.
- An `AGENTS.md` keeps the rules agents get wrong and the risky ones; everything else is a pointer
  to `--help`, a recipe or a doc. Title it `# <Area> agentic instructions`.
- Docs fall in four categories, each for its own reader. Put content in the one whose reader needs
  it:
  - User docs, for people installing and running Dotcore: the root `README.md`, `docs/install.md`,
    `docs/usage.md`, `docs/models.md`, `docs/engines.md`, `docs/apps.md`, `docs/scheduling.md` and
    `SECURITY.md`. They say what you can do and where: which console screen or `dotc` command. The
    console and `dotc` guide each task, so these docs don't describe what the screen or command
    already shows. Write to the reader as "you", in the words the console uses, never component,
    crate or code names.
    Describe behavior only when it changes what users should do or helps them make a decision.
    When a fix makes a warning obsolete, prefer removing the warning over explaining the fix.
    Keep internal policies, timing and recovery mechanics in the specs.
  - Development docs, for people changing Dotcore: `docs/development/`, `CONTRIBUTING.md` and the
    folder READMEs, such as `apps/` and `engines/`. They say how to set up, build, test and change
    each area, and what a folder holds and how it fits. Write them as steps and facts a newcomer can
    follow, naming the recipe for each workflow (see [Development](#development)).
  - Agent docs, for coding agents: `AGENTS.md` files and skills. They hold the rules agents get
    wrong and the risky ones, and point to the user and development docs for the rest. Write them
    as short imperative rules, each with its reason when it isn't obvious.
  - Specs, for anyone deciding how Dotcore should work: `docs/specs/`. They state the product
    intent and the target architecture, not how to use Dotcore or what is built yet;
    [`docs/specs/AGENTS.md`](docs/specs/AGENTS.md) owns their structure and writing rules.
- A README repeating the docs under it is on purpose: it is the quick start, they are the detail.
  Only state a fact once among docs at the same level.
- A README is for a person browsing: what the folder is, how it fits, where to go next. Procedures,
  rules and checks for changing it go in the folder's `AGENTS.md`, which the README may link.
  `docs/` holds the guides people follow to use and develop Dotcore, and the product and
  architecture specs.
- Docs state current facts once: when a change makes one false (`docs/`, READMEs, agent files),
  rewrite or delete it in the same change; never append dated addenda or migration notes.
- Guides and READMEs tell a reader how to do something. A code change needs a doc change only
  when it changes what the reader does. They list what a task needs, so don't write that a
  command doesn't need something ("works without a configured site").
- Keep run logs, evidence and qualification results out of READMEs and docs; version control holds
  their history.

## Version control

- Use semantic commit messages: `<type>(<scope>): <description>`
- Types: `feat`, `fix`, `refactor`, `perf`, `style`, `test`, `docs`, `chore`
  - Type a change by the work that carries it: code arriving with its tests, documents, or a
    dependency bump takes the code's type
- Scopes: the top-level area the change lives in: `apps`, `backend`, `catalog`, `docs`, `engines`,
  `frontend`, `installer`, `proto`, `dev`
  - `dev` is for the development stack, workspace environment, and harness (`dev/**`, `justfile`,
    `nix`, etc.)
  - A `docs` change takes the area the document covers
  - Use `*` for repository-wide changes, such as the root `README.md` or the root instructions, for
    example `docs(*): restructure the root README`
- Split work that spans backend, frontend and protos into one change per area. A change may not be
  fully functional on its own (a proto change may not compile without its backend change)

## Glossary

- Add a term here only when it is Dotcore's own and not obvious from its words, or when it gets
  confused with another. Implementation and development vocabulary (data files, test fixtures,
  internal types) stays in the code and its area's `AGENTS.md`.
- Common concepts keep their usual meaning. Reuse these words in code, docs and plans; don't
  invent synonyms. The specs (`docs/specs/`) explain how they relate.
- Write domain nouns in lowercase mid-sentence in every human-readable text: docs, comments, logs,
  errors, test names, CLI output and UI copy (`the console`, `the master catalog`, `site not
  found`). Capitalize only sentence and heading starts, proper names (Dotcore, OpenAI, Docker),
  acronyms (API, OS) and exact code identifiers, which go in backticks (`` `Site` ``).

- **catalog**: the immutable declarations Dotcore can deploy: models, applications, engine
  releases, hardware classes, `UpstreamModelTemplate`s. The **master catalog** is the platform's,
  apart from site or development additions.
- **model-local engine configuration**: one model's launch recipe on one engine (artifact bindings,
  approved engine artifacts, request kinds, sizing, hardware support, the engine parameters that
  apply).
- **model profile**: a preset of defaults and engine parameter visibility overrides for one or
  more engine configurations, variants of one launch recipe that resolution picks from per target;
  never holds a total context or context per request value.
- **engine release**: one version of an engine (llama.cpp, vLLM), the parameters it exposes and
  its **context behavior**: how the engine uses total context. An **engine artifact** is one
  runnable build of it.
- **engine line**: the releases of one engine that configurations run, each with a role: the
  **default**, at most one **candidate** under evaluation, **pinned** releases kept for the
  configurations that pin them, and **retired** names kept so old sizing marks still resolve. Its
  **same-sizing** entries say two releases hold memory the same way.
- **deprecated model**: a catalog model that newer ones have overtaken at its size. It stays
  deployable, but default listings hide it, recommendations never name it and it needs no sizing
  work. Not a **retired** engine release, which is a removed one.
- **hardware class**: a kind of execution hardware, nothing model-specific. **Hardware support** is
  a configuration's memory minimums and sizing constants for one class.
- **use case**: what an operator runs Dotcore for (chat assistant, coding, image generation); a
  fixed list, distinct from inference request kinds. Each use case has at most one app; models
  serve the use cases that have model lists.
- **model recommendation**: a master-catalog entry naming a model profile to run on a hardware
  class for a use case, in priority order, with optional memory minimums and an optional context
  per request (the profile still holds none); advisory, never used for admission or placement.
- **maximum context**: the largest context one request can use with the model's weights; a
  configuration may lower it. No "effective" variant.
- **memory mode**: how a deployment's memory is decided, picked at creation. **By context**: you set
  the context and the engine gets exact settings. **Full GPU**: the engine sizes itself against the
  whole pool. The mode a request that names none gets is in
  [models](docs/specs/models.md#memory-modes).
- **whole-pool claim**: all the memory a target's pools can give one deployment at creation: what is
  free there less fit's headroom, on dedicated and unified memory alike. Held while the deployment
  runs in full GPU.
- **started context**: the context an engine reports after it starts: the total, the context per
  request, or both. A context per request that is set is checked against it in either mode; an
  empty one takes it as the answer.
- **total context** (`total-context`): the context pool an engine holds for its requests. In full
  GPU it is the engine's answer, never set. Otherwise, unless set, it is the **derived total**: what
  the engine release's context behavior derives from context per request and parallel requests. Some
  engines also keep prompt prefixes in a larger one.
- **overcommitted**: total context below the derived total, so not every parallel request can hold
  its full context per request at once; advisory, never blocks a launch.
- **context per request** (`context-per-request`): the largest context one request may use in a
  deployment; at most the maximum and the total context. In full GPU it may stay empty where the
  engine can pick it, and the engine decides.
- **parallel requests** (`parallel-requests`): requests generated at once; more wait in a queue.
  With context per request, it sizes the total context.
- **sized**: a configuration's hardware class and binding that a sizing evidence mark covers. A
  **not-sized** one still deploys, in full GPU or by context where its engine needs no sized value,
  and is never recommended.
- **sized on a release**: a configuration's sizing evidence applies to that release. The
  [catalog rules](docs/specs/catalog.md#sizing) say when it shares sizing with the default or
  the marked release and when an exact match is required.
- **sizing evidence**: a mark on a sized class or binding saying how well its sizing is
  established (rough or fitted), on what date and on which engine release the configuration ran
  then. See [catalog](docs/specs/catalog.md#sizing).
- **sizing scenario**: the context per request, parallel requests and optional total context an
  operator picks to estimate memory; advisory, never used for admission or placement.
- **memory pool**: memory a target draws from: one pool per dedicated GPU, and one host pool per
  node, which unified GPUs share.
- **total memory use**: all the memory one workload takes from a unified host pool, its accelerator
  allocations and its processes' own memory together; attributed GPU memory alone falls short of it
  on NVIDIA unified GPUs.
- **occupancy**: what is in use in a memory pool: measured use per deployment, other use, and
  claims. A **claim** is a starting model deployment's estimate, counted until it reports measured
  use, or while its process is loaded when it is claimed while running (full GPU, growing engines);
  advisory, never a reservation.
- **demand**: a configuration's estimated bytes per memory pool on one target.
- **placement preview**: the capacity component's answer for one configuration on one target: each
  pool's occupancy with the demand and the fit line.
- **machine description**: hardware as data: platform, host memory, and each GPU's memory and
  architecture. A **declared machine** is the description a node reports instead of its real
  hardware, resolved when the node is created and kept with it.
- **model deployment** / **application deployment**: one deployed model or app, desired and
  observed state. An **upstream model deployment** points at a configured upstream endpoint
  instead of a local workload.
- **inference route**: the `model` name callers use; its members are model deployments.
- **model share**: a site's revocable grant letting one other Dotcore site, the **receiving site**,
  call one of its inference routes, held by the route's identity. The receiving site adds it as an
  upstream model deployment, a **friend's model**. Not federation: neither site runs workloads on
  the other's machines.
- **inference request kind**: chat or decision. A **decision request** answers typed questions with
  per-option probabilities from one model pass, not generated text.
- **scheduling rule**: an operator's policy that pauses and wakes the model deployments it targets
  by identity; it stands apart from them and never changes their configuration. A deployment has at
  most one rule of each kind.
- **swap group**: a scheduling rule kind whose model deployments take turns in memory. A request
  for a paused member pauses just enough running members that share its memory pools, by the
  capacity estimate, then wakes it; fit chooses who pauses, never refuses the wake.
- **`SiteNode`**: a node's stable membership in a site; not its health or workloads.
- **execution target**: where workloads run on one node: one platform, its devices, one model or
  application runtime. Its platform is the workloads' (linux/arm64 for Docker Desktop on a Mac),
  not the node's OS.
- **native runtime**: workloads as host processes, each held by a launcher that can outlive server
  restarts.
- **simulated**: a fake realization of one local deployment on a declared machine, for development;
  it uses its estimate of the machine's memory and reports a started context, by the rules in
  [runtime](docs/specs/runtime.md#runtime-backends). Not a catalog kind or site mode.
- **Docker image derivation**: a flake package defining one Docker image (a loader, plus an
  optional stored image). A **Docker-delivered Nix artifact** is a catalog artifact whose package
  is one.

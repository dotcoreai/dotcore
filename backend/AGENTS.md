# Backend agentic instructions

## Code map

```
backend/
├── cli/               `dotc` executable (dotc): commands, root path options, guided prompts, terminal layout
├── core/              top crate (dotcore): controllers, router, dispatch, logs, server, composition
│   ├── src/composition/    composition root: process configuration and wiring
│   ├── src/model/          inference controller, memory parameter largest fit
│   ├── src/machine_recommendation.rs  recommendations for one described machine outside any site
│   ├── src/application/    application controller
│   ├── src/hardware/       owner-neutral hardware selection, attribution and the site workload source
│   │   └── capacity/       capacity component: memory pools, occupancy, demand, fit, largest fit, starting value, placement preview, node pools
│   ├── src/serving_state/  serving targets, deployment request activity, wake signals
│   ├── src/route_manager/  inference routes
│   ├── src/scheduler/      model scheduler: scheduling rules, automatic pauses and wakes
│   ├── src/router/         inference request handling
│   ├── src/dispatch/       controller runtime actions under site lifecycle fencing
│   ├── src/inference/      engine-neutral inference contracts: adapter types, wire codecs, request controls
│   ├── src/server/         listeners and transport assembly
│   ├── src/{diagnostic/,deployment_logs/}, management_logs.rs, logging.rs   logs
│   ├── src/{metrics.rs,metric_stream.rs}   observability transport: management metrics API and node metric bucket streams
│   ├── src/resource_watch/ management resource watches: owner reads published per manager tick
│   ├── src/node_memory/    node memory read: every node's pools with every lane's deployments, and its management service
│   ├── src/telemetry/      workload resource records and sizing fit
│   ├── src/development/    direct development workload launch
│   └── {src/testing.rs,tests/}   integration test binaries and their test-only entry points (see Tests)
├── site/              site state authority (dotcore-site): repository, site store and node store, desired views and fencing, nodes, membership, initial site, reset
├── artifact/          artifact manager (dotcore-artifact)
├── catalog/           catalog declarations and sizing (dotcore-catalog)
├── runtime/           owner-neutral runtime contracts (dotcore-runtime)
├── runtime_backends/  Docker, native and simulated backends, backend registry (dotcore-runtime-backends)
├── node_hardware/     node hardware facts, signal sampling, declared machines and the hardware simulated inference offers, in `simulated/` (dotcore-node-hardware)
├── observability/     metric descriptors, time-aligned aggregates, metric store boundary and in-memory store, node metric forwarder and bucket stream ingest (dotcore-observability)
├── domain/            shared primitives, backend clock and timing policy, fs_sync, shared unit-test support (dotcore-domain)
├── host_process/      raw host process facts (dotcore-host-process)
├── launcher/          per-workload process holder binary and its supervisor client (dotcore-launcher)
├── nvml/              sole NVML boundary (dotcore-nvml)
├── proto/             generated bindings
└── fixtures/          shared test fixtures
```

- Crate layers, lowest first: the leaves `proto`, `nvml`, `host_process` and `launcher`; then `domain`; then `catalog`, `runtime`, `node_hardware`, `observability` and `artifact`; then `site` and `runtime_backends`; then `core`; then `cli`. A crate imports only lower layers; each crate's `Cargo.toml` holds its exact dependency list and its `description`.

## Workflow

- Use `just backend::<recipe>` from the repository root. Before completing backend changes, run `format`, `clippy`, `test` and `build`.
- Development builds carry line tables only; use the `debugging` Cargo profile when you need full debug symbols.
- Follow [`dev/AGENTS.md`](../dev/AGENTS.md) for the development stack, the workspace environment and `DOTCORE_BACKEND_RUN_MODE`. Composition owns the `DOTCORE_*` variables the backend reads; `dev/workspace-environment.mjs` derives them.
- Every crate is published to crates.io, and each one must build from its own package: no build input outside its folder. `proto/dotcore` is a link to the repository's contracts for that reason; keep it a link. A new workspace crate:
  - inherits the shared package fields (`version`, `license`, `repository`, `homepage`, `readme`) with `.workspace = true`, and gets a `[workspace.dependencies]` entry with its version
  - must pass `cargo package` before it lands
  - tell the maintainers in the change description: once it is first published, a maintainer adds the maintainers team as its owner with `cargo owner --add github:dotcoreai:maintainers <crate>`
- Publishing is a maintainer action through `just backend::publish`. Agents may run `cargo package` or `cargo publish --dry-run`, never a real publish.

## Design

- The running server's in-memory site is the declarative authority (`docs/specs/sites.md`). Owner-scoped mutations update only their section, write `site.yaml` and notify controllers to reconcile from memory; a write failure is an error but never rolls back the in-memory mutation. Membership is the exception: it is persist-or-reject, accepted in memory only once written, because a join hands the node its identity. Never add a hidden desired-state store.
- Retained `state.pb` holds observed and historical model and application state in owner sections, never desired declarations or deployment configuration. Owner repositories are scoped access to the shared `site.yaml` and `state.pb`, not separate files.
- Lower crates never import higher ones (layers under Code map). Library crates stay invocation-neutral: docs and errors never name `dotc` commands or flags, and state remedies in domain terms ("reset the site"); the CLI adds command hints by matching typed errors or transport reason codes.
- `core` module order, lowest first. A module imports only lower rows, never its own row, so a row never needs a mutual import. Test code is exempt, except under `inference/` and `model/engine/`, which must stay movable into their own crates; a file of a `#[cfg(test)]` module is test code. The module order test (`core/tests/backend/module_order.rs`) enforces it with an allow list of today's violations: shrink it, never add to it.
  - Top level: `logging`, `metrics`, `secret_generator`, `management_logs`, `workload_storage` and `workload_metrics`; then `inference`; then `hardware`, `dispatch`, `deployment_logs` and `telemetry`; then `serving_state`; then `route_manager`; then `model` and `application`; then `router` and `scheduler`; then `node_memory`, `diagnostic`, `metric_stream` and `machine_recommendation`; then `resource_watch` and `server`; then `composition`, `development` and `testing`.
  - Inside `model`, one module per row: `domain`, `state`, `upstream`, `resolved`, `engine_pin`, `engine`, `selection`, `memory_mode`, `resolution`, `memory_parameter_fit`, `sizing_scenario`, `advisory`, `placement_preview`, `compatibility`, `recommendation`, `repository`, `controller`, `service`.
  - A move or rename that changes a row updates this list in the same change.
- An inherent impl lives in its type's module, so a reader finds a type's methods where it is defined.
- Proto messages are the domain model. Declarations, current state and snapshots are the generated messages that `site.yaml` and `state.pb` store. Never add a Rust struct that mirrors a message, or a mapping layer between them; add a type only for an invariant a message can't hold.
  - Read a proto enum field through its generated typed getter (`state.status() == ModelDeploymentStatus::Failed`), never by comparing the integer (`== X as i32`). Use `Enum::try_from(field)` where an unknown value must be an error or the comparison is against the default variant, since the getter reads unknown values as the default. `X as i32` only sets a field.
  - RPC envelopes stop at the service. A controller, planner or repository method takes typed arguments and returns the messages themselves (`Vec<ModelDeployment>`), never a `List*Response` or a `*Request`. A creation payload passed through whole, and a multi-field answer message such as an estimate, are domain messages and may cross.
- Names:
  - A top-level `core` module carries its spec component's name or its proto package where it has one; otherwise a glossary or spec term. One word names one concept across crate, module, type and docs; glossary and spec words win.
  - Both lanes use the same role words: `owner` for the manager side, `realizer` for node-local reconciliation (the spec's inference controller and node-local reconciliation). The spec name stays only on the public handle.
  - Suffixes keep their repository meaning: `*Repository` is an owner's scoped access to site records, `*Store` the durable holder, `*Source` and `*Sink` ports, `*Service` the gRPC edge, `*Dependencies` a constructor bundle, `-er` an actor. An implementation is a backing type plus a trait. A pure classifier is a noun function returning an enum of the same name.
  - A file name is unambiguous inside its lane (`owner/` and `realizer/` never both hold a `state.rs`), so a search hit names its side.
  - No new name uses `Decision*`, `Plan*` for a launch, or a bare `fit`.
- Seams:
  - No trait method defaults to an error or "unavailable"; an implementation that can't serve a method doesn't implement the trait.
  - A lifecycle trait carries no planning read (preview, estimate, compatibility, recommendation); planners read apart from the declaration repository.
  - Install every production dependency at construction, never later through an optional slot.
- A component's public service lives in the crate owning that component. `core` hosts the transport adapter of a proto-free crate (`observability`) and services combining several owners (`resource_watch/`), which owner crates cannot import.
- Run blocking work outside async executors, bound its concurrency by its physical owner, and keep cancellation and partial failure observable. [`proto/AGENTS.md`](../proto/AGENTS.md) owns each operation's latency and cost contract.
- Workload containers never use container DNS for site host names: the launch names them in `host_aliases`, and the hosting node's runtime resolves and pins them as host entries.
- Deployment secret values travel in `SecretValue` (`dotcore-domain`) from where a controller reads them for a launch to the runtime backend. Only the code handing a value to a workload, a client or the deployment record calls `expose()`; never hash a secret into an identity that leaves the node, such as a launch generation.
- Only `backend/nvml` depends on `nvml-wrapper` and discovers the vendor library, in code. Every other crate goes through `dotcore-nvml`; never rely on `LD_LIBRARY_PATH` or `opengl-driver` paths.
- Keep hardware behind a description. Only the code that reads real hardware (`nvml`, the `node_hardware` collectors and the runtime backends) touches the actual GPU or computer; everything else works from the machine description and never checks for a specific vendor, GPU model or the local computer. When a hardware difference matters and the description can't express it, extend the description (or the simulated runtime) so it can, rather than adding code for one machine.
- Prefer trait objects at injectable boundaries that are not performance-sensitive. Keep a generic only for a measured performance need or an ownership or lifetime constraint, and document why; declare a generic struct parameter's single trait role as a bound on the struct.

## Code style

- The backend targets only Linux and macOS. Use `std::os::unix` directly; never add `cfg(unix)`, `cfg(not(unix))` or `cfg(windows)` gates. Use `cfg(target_os = ...)` only for real Linux versus macOS differences.
- A module with child modules uses `<module>/mod.rs`, never also `<module>.rs`. Use snake_case file names.
- Give an item the narrowest visibility that compiles: `pub` only when another crate uses it, `pub(crate)` for cross-module use, `pub(super)` when only its parent uses it, private otherwise. Never widen visibility for symmetry with neighbours.
- A `pub use` re-exports only from a private module; an item has one public path. `core/tests/backend/public_paths.rs` enforces it for `lib.rs` and `mod.rs`.
- Order `use` blocks std, then external crates (`dotcore_*` workspace crates included), then `crate`/`super`/`self`, with one blank line between groups; rustfmt only sorts within a group.
- Keep one inherent impl directly after its type unless responsibility modules justify a split. Put exactly one blank line between functions, impl blocks and adjacent enum variants (the blank line goes before a variant's attributes and docs).
- Every authored module opens with a `//!` doc a junior developer can read first: a one-line summary, a blank line, then two or three plain sentences on what it does for its callers and its guarantees, naming no internal items. Library crates name the component or capability. Major components also state their boundary. Model: `backend/catalog/src/sizing/expression.rs`.
- Give public value and error types and non-trivial public APIs short capability-focused docs.
- An engine that reads its own variant of a per-engine enum (configuration, resolved state) matches every other variant with `_`, so adding an engine doesn't touch the others. Keep matches exhaustive where each engine needs its own answer, such as dispatch and the engine list.
- Prefer root-cause fixes over lint suppressions. Every suppression gives `reason = "..."`, with `#[expect]` when the lint reliably fires; generated bindings may use one justified crate-level suppression.
- `backend/proto` holds only generated bindings and generic protobuf utilities; [`proto/AGENTS.md`](../proto/AGENTS.md) owns generation.

## Errors

- Authored error types derive `Debug` and `thiserror::Error` and declare messages and sources through `thiserror` attributes; a manual `Error` impl needs a documented constraint.
- Messages carry stable, source-independent context; dynamic fields and sources supplement it but never form the whole message. Use a transparent variant only to forward the wrapped error as the complete message.
- Preserve source chains and backtraces: add context with `anyhow::Error::new(source).context(..)` or `.context(..)`, and use `anyhow!(..)` only for a dynamic leaf with no source. Never stringify or repeat a retained source; use a `String` payload only when an external API forces it.
- Keep error data in its owning variant. Box only the field behind `clippy::result_large_err`; add a standalone error type only for independent behavior or several owners.
- Transport boundaries project explicit safe messages, never internal diagnostics. Only the local site-administrator CLI may print the full diagnostic chain on stderr.

## Logging

- Make important operations and decisions visible with direct `tracing` events (`info!`, `debug!`, `warn!`, `error!`) carrying identifiers and decision or outcome context; spans alone are not enough.
- Spans carry immutable correlation and duration. Record changing lifecycle state and repeated outcomes as events, never repeated `Span::record` on a long-lived span; a one-time terminal field on a short-lived span is fine.
- Emit success, transition or readiness events only after the state change or publication succeeds. Avoid unchanged-loop noise, especially at `info!`.

## Tests

- Test-only items with no production caller compile only under their crate's `test-support` feature, which test builds enable and production never does. `dotcore`'s feature enables the lower crates' features; integration and CLI tests reach test-only items through `dotcore::testing`, unit tests through `crate::`. The feature only adds items and never changes default behavior, because CLI process tests run the `dotc` built with it.
- Test-only methods stay in their type's impl, last in that impl, gated `#[cfg(any(test, feature = "test-support"))]` (`#[cfg(test)]` when only unit tests use them). Test-only free items (fixtures, fakes, helpers) go after `mod tests`.
- Every behavior duration lives in `Timing` (`domain/src/timing.rs`), composed into the component that waits on it; never add a behavior duration const or a per-timer test knob. Review holds this rule; a constant stays outside `Timing` only when it bounds real I/O or a real process, or is a fixed contract. Production code waits through the backend clock; a wait on real I/O or a real process goes through `dotcore_domain::real_time` instead, and clippy rejects any other Tokio timer and `SystemTime::now`. Wall time comes from the clock; `real_time::wall_now` serves records of what really happened. A relation between policy durations belongs in `Timing::check()`, which runs when the server is composed, so an invalid policy fails at startup. Wall-aligned schedules, such as node status slots and metric buckets, keep their alignment under every preset. A test scales a duration only for its own margins, such as a wait just inside or past a bound.
- Tests run `Timing::test()` on one of two clocks: by default a manual clock (real time plus the test's advances; in-process harnesses start it at a fixed wall origin), and for exact counts or exact elapsed time a frozen `VirtualClock` the test advances. Subprocesses get their timing through `ProcessSettings` or `TEST_TIMING_ENVIRONMENT`.
- Unit tests stay in the module file; a test block over about 1k lines may move to `<module>/tests.rs`. Module-local test support goes after the tests that use it.
- Whole-backend, transport, multi-node and Docker-, NVIDIA- or Apple-gated suites are modules of the matching `core/tests/` binary (`backend`, `transport`, `multi_node`, `gated`), never a new binary. Run gated suites the local machine cannot host on a remote development host (`just dev::remote::run`, see `dev/AGENTS.md`).
- A port a test chooses before something else binds it comes from `dotcore_domain::test_support::ports::reserve_port` (`dotcore::testing` for CLI tests), held while it may be bound; never from a `bind(…, 0)` released before use.
- Never add artificial load to reproduce a flaky test: no busy loops, load generators, background test runs or parallel copies of the suite. The machine is the developer's own and stays usable. Repeat a test in the foreground with nextest's stress mode (`--stress-count`) and a capped `--test-threads`. When a reproduction needs more load, more runs or a long duration, stop and ask the user with a plan: what runs, for how long, and the CPU and memory it takes.
- Test catalog behavior with minimal synthetic fixtures. Never assert individual committed declarations or enumerate them; repository tests may only check that the whole catalog loads and generic invariants hold.
- Test hardware-dependent behavior on simulated hardware: compose the GPUs the test needs on the default simulated host, or declare a description in the test, rather than defaulting to a whole machine from `node_hardware/simulated/machines/`; it then runs everywhere in `just check`. If the simulation can't reproduce what you need to test, improve the simulation first; reaching for real hardware is the exception.
- Real-hardware tests only confirm that the simulation matches reality: that hardware readings match the description, that engines use the memory we estimate, and that a platform runtime behaves as the simulated runtime assumes. Run them when that match may have changed (hardware reading code, an engine version, a sizing formula, a new kind of machine), not for each feature. The real machines they compare readings with are test data in `core/tests/gated/machines/`, never simulated choices.
- Hardware tests are named `hw_docker_`, `hw_nvidia_`, `hw_nvidia5090_`, `hw_gb10_` or `hw_apple_` and `#[ignore]`d with a reason naming their recipe; other ignored tests end in `_helper` or `_stub`, or start with `net_`. The coverage gate in `just check` enforces it.
- Real-host tests use the smallest pinned model fixture the engine supports. Run production-sized models only for separately approved model-specific qualification.
- Whenever work tests, deploys or downloads models, run every backend involved, local or remote, in `dev-release` mode first; a debug backend verifies model digests so slowly that downloads look stuck. [`dev/AGENTS.md`](../dev/AGENTS.md) says how to switch.

## CLI code

- Commands are `dotc <noun> <verb>`. Reuse the existing verbs (`list`, `show`, `catalog`, `deploy`, `pause`, `resume`, `teardown`, `logs`, `wait`) before adding one, with the same meaning in every group. `wait` blocks until a deployment reaches an outcome and exits with it, which neither `show` (a snapshot) nor `logs --follow` (never ends) does.
- Aliases follow one policy in every group: `ls` for `list`, and plural nouns (`models`) as hidden aliases. A group's help describes the group; clap lists its verbs.
- Flags keep one name everywhere: `--name` for a display name, `--yes` to answer confirmations, `--manager` for the manager address, and the global `--yaml`.
- Streams:
  - stdout carries human output, or exactly one YAML document per result under `--yaml`.
  - stderr carries failures, warnings, notices, progress and diagnostics.
  - Prompts, their context (reviews before a confirmation, commands to run on another machine) and confirmations use the controlling terminal (`/dev/tty`), never stdout or stderr.
  - The server-run path is the exception: it writes only the exact three-line startup protocol to stdout. The `dev workload` JSON process protocol is the harness's contract and stays as is.
- Every command with a result takes `--yaml`; `server`, `code`, `dev workload` and `dev telemetry` have none and refuse it.
- `--yaml` never prompts: a command that would ask fails, naming the flag that answers it. A failure prints nothing on stdout, its plain failure on stderr, and exits non-zero; errors are never YAML. A streaming command prints one document per entry, separated by `---`; a long-running one prints progress on stderr and one final document.
- A YAML document is the management response's proto JSON mapping (`pbjson`) rendered through `cli/src/output.rs`, plus the fields the CLI adds, such as resolved node names and the UTF-8 `text` of a log line next to its raw `content`. A view is an envelope of proto messages plus resolved names (a `#[serde(flatten)]` message beside the added fields), never a reshaping: no renamed, derived or dropped fields. Write one only when no single response holds the result. Mask secret values in the message unless the command's reveal flag is given.
- Commands that take a deployment, node or route resolve it through the shared resolver (`cli/src/reference.rs`), passing every candidate with its ID, shown name and aliases; never match names or IDs by hand. Its order (exact ID, exact name, ID fragment, name prefix, name words) is fixed: the first step that matches decides, and several matches there fail listing them, even when a later step would single one out.
- Shell completion (`cli/src/completion.rs`) answers the shell on stdout before anything else runs in `main`. A completer never prints, prompts or blocks: it bounds its manager read and offers nothing on failure. Arguments get IDs by their value name within their group (`DEPLOYMENT`, `MODEL`, `APP`), so a new command that takes one keeps that value name.
- Human output goes through the shared terminal layout (`cli/src/terminal/`) and failure rendering (`cli/src/failure.rs`); never hand-format tables, alignment or spacing. A failure is a one-line verdict, facts and copyable next commands; the cause chain shows only with `--verbose`.
- Success output carries a next command only when the result doesn't work until the operator runs it, such as starting a site that was just created. Other follow-ups are info or warning lines, or nothing: a list command after a removal is noise.
- Wording is short and sentence case: say what happened or is asked, in operator words (`node`, `site`, `model`) rather than code identifiers, one success line per outcome; review blocks show only what the operator decides on. Explanations belong in `--help` and `docs/usage.md`.
- YAML documents, the startup protocol, exit codes and non-terminal stderr keep their plain stable form.
- The `dotc model deploy` and `dotc app deploy` wizards (`cli/src/model/wizard/`, `cli/src/application/wizard.rs`) mirror the console's model and app deploy dialogs: the same steps, order, field placement and labels. The console leads: a dialog change is decided there, and the wizard follows it in the same change or records in its change why it differs. A wizard change to its steps, order, placement or labels is made in the console first, or added to the terminal differences listed above the wizard's `Step` enum. Context values, bounds, fits and warnings come from the server's answers, never from CLI arithmetic.
- Agent guides (`dotc --skill`) teach coding agents to use `dotc`; every agent reads the root one, so keep it small:
  - The root guide (`cli/src/skill/guide.md`) holds only what every command group shares: what `dotc` is, output and `--yaml` rules, references. The command list is generated.
  - A group's workflow goes in its own guide (`cli/src/skill/<group>.md`, listed in `GROUP_GUIDES`, printed by `dotc <group> --skill`), never in the root. Add one only when the group has a workflow its command list doesn't make obvious.
  - A guide is a map, not a reference: which commands to run in which order, and the few rules an agent would get wrong. It points to `--help` for everything else and never lists flags, their syntax, defaults, ranges, exit codes or output formats, which `--help` and the server own. Short sentences and lists; at most 40 lines.
  - A new flag, option or feature adds nothing to a guide: `--help` documents it. Add a line only when an agent would misuse a command without it, and cut or merge another so the guide doesn't grow.
  - Keep guides true: a change that makes a guide line wrong fixes or deletes it in the same change. A contract test parses every `dotc` line a guide shows, but only a reader catches a wrong explanation.

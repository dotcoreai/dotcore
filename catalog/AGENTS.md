# Catalog agentic instructions

`catalog/` holds the master catalog: one YAML file per app, engine release, engine line, model,
hardware class and recommendation list. The [catalog spec](../docs/specs/catalog.md) says what each declaration
is, and `backend/catalog/` loads and validates them.

[`engines/AGENTS.md`](../engines/AGENTS.md) says where engine rules live.

## Declarations

- Leave out optional fields you cannot support.
- Set `intelligence.overall` only from Dotcore's internal evaluation project. Leave it unset for
  new models without a result. Never estimate a score, copy another model's score or use an
  external leaderboard.
- A model or an app declares its upstream `license`: an SPDX id, and a `termsUrl` to the terms.
  Use `custom` or `LicenseRef-<name>` for non-standard terms; they require the URL. Take it from the
  upstream repository at the pinned version. It is display metadata only.
- An engine release declares `releasedOn`: the UTC calendar date of the upstream commit it pins,
  the tag's commit for a tagged release, read on the public upstream repository. Operators see
  releases newest first by it, so never use the date Dotcore added or built the release.
- Model options (vision, speculative decoding) are what an operator turns on when deploying. Don't
  add a profile that only turns an option on, such as a "with vision" profile: declare the option
  as basic. When sizing the configuration, cover every value.
- When one launch recipe needs a configuration per kind of hardware (a build or setting per
  hardware class), list them all in one profile's `configurationIds` instead of a profile per host.
  Keep the same engine line and pin across all variants of a profile. The
  [catalog spec](../docs/specs/catalog.md#validating-a-catalog) says what else they share.
- A release has one role. A configuration's `pinnedEngineReleaseId` must name a release in
  the line's `pinned` list, never its default or candidate.

- Mark a model `deprecated: true` when a newer catalog model overtakes it at its size. It stays in
  the catalog and a bump never deletes it. Never add it to a recommendation list or size it.
- When a candidate breaks a deprecated model, the model must stay on its working release.
  Follow [bump-engines](../.agents/skills/bump-engines/SKILL.md#bump) if the required pin
  conflicts with the release's role. For a permanent pin, say in a plain comment, not a
  `CHECK`, that the model is deprecated and stays on this release. Keep the release in
  `pinned` as long as the model uses it. Never unpin it. The
  [catalog spec](../docs/specs/catalog.md#engine-line) says what a pinned deprecated
  configuration validates and deploys on.

## Vision

- Set `maximumImageCount` for the whole request, including chat history. Aim for the highest
  safe count across the profile's hardware, bindings and supported releases. Establish it with
  the [vision checks](../.agents/skills/add-model/vision.md), never by copying a neighbor's
  limit. Explain the bound beside the declaration.
- If full-size pictures cost too much together, use `maximumTotalPixels` to bound decoding
  without excluding long lists of thumbnails. Preserve the old count times `maximumPixels`.

## Sizing

- Every sized hardware class or binding carries an `evidence` mark; the
  [catalog spec](../docs/specs/catalog.md#sizing) says what it covers. Give the level its source
  supports: `FITTED` when the base and the default launch's context slope were measured on that
  class, `ROUGH` otherwise (copied from another class, derived, a single operating point, or
  unclear).
- Set `date` (`YYYY-MM-DD`) to the day the constants the mark covers were last established: change
  it with a measurement or refit, never with a rename or a move between layers.
- Name `engineReleaseId` on every mark. It must belong to the configuration's engine line,
  including its `retired` names. Use the release the configuration ran when the constants were
  set, the oldest when terms come from several. For a shared pool controlled only by a request
  cap, use evidence from the [exact release](../docs/specs/catalog.md#sizing).
- An engine bump never edits a mark, its date included: it records where and when the sizing was
  established, so a bump's search and replace of the old release id leaves marks alone.
- On a class that can be unified (its selector doesn't require dedicated memory), one pool holds
  both estimates, so together they must cover the workload's peak total memory use
  ([catalog spec](../docs/specs/catalog.md#sizing)). Sizing only the GPU memory there is the
  mistake agents keep making.
  - On NVIDIA, give a live `hostMemory` estimate for what the engine holds beside its GPU
    allocations, its own process memory included: a flat constant only when measured flat across
    three contexts, else a slope. Follow `clef-flash` on `nvidia-unified` and Qwen4 on Basalt on
    `nvidia-gb10`.
  - On Apple, the measured memory is already the whole process tree, so the accelerator estimate
    covers it and the host estimate stays unavailable, as in `clef-flash`.
  - A memory parameter never shrinks the two estimates' sum there. A new `FITTED` mark needs
    `dotc dev telemetry check` to pass on records that read total memory use. The backend's
    catalog contract tests check the declarations.

## Parameters

- Default parallel requests to two in engine releases, including releases that models pin. Keep
  lower defaults where needed. A profile override follows the same rule. This is a default, not
  a limit on what an operator can choose.
- Every parameter bound (length bounds, ranges, accepted values) comes from the app, engine or
  model it describes, verified there at the pinned version. Never pick a cap: an engine with no
  limit declares no maximum. A short YAML comment states the fact in plain words (what the engine
  does, or that it sets no maximum). It names no upstream file, line, function or constant; links
  to public docs or model cards are fine. Test fixtures carry no such comments. The one exception
  is Dotcore's context floor, the smallest context minimum, which an engine YAML names as its
  source ([catalog spec](../docs/specs/catalog.md#invariants)).
- The same rule covers every field of an engine release's `contextBehavior` and every
  `engineSizedParameterIds` entry: verify it
  against the engine at the pin, and where upstream isn't public, against our wrapper or adapter,
  marking the field observed. The comment states the behavior in plain words. The total context and host cache
  descriptions say what the block declares, in the operator's words.
- Group parameters that belong together under `parameterGroups`, and set each member's `groupId`;
  members are contiguous. A plain group has a display name and a description.
- Every engine parameter (hidden ones too, since a profile may unhide them), app parameter, plain
  group and model option has a `summary`: one line that tells a newcomer what the field does for
  the operator, without restating the label, at most 100 characters. The description keeps the
  detail. A switched group has no summary; its switch parameter's is shown.
- Only apps declare conditions. For an optional set of parameters, make a switched group whose
  `switchParameterId` is its boolean first member: that parameter titles the group and enables the
  others. For one dependent parameter, set `enabledByParameterId`. A disabled parameter keeps no
  value and its bindings never apply.
- `proto/dotcore/catalog/v1/parameter.proto` owns the full rules for groups and conditions.

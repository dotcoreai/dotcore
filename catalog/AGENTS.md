# Catalog agentic instructions

`catalog/` holds the master catalog: one YAML file per app, engine release, engine line, model,
hardware class and recommendation list. The [catalog spec](../docs/specs/catalog.md) says what each declaration
is, and `backend/catalog/` loads and validates them.

Use the `add-app` skill to add an app, the `add-model` skill to add a model and the `bump-engines`
skill to bump an engine. [`engines/AGENTS.md`](../engines/AGENTS.md) says where engine rules live.

## Declarations

- Leave out optional fields you cannot support.
- A model or an app declares its upstream `license`: an SPDX id, and a `termsUrl` to the terms.
  Use `custom` or `LicenseRef-<name>` for non-standard terms; they require the URL. Take it from the
  upstream repository at the pinned version. It is display metadata only.
- An engine release declares `releasedOn`: the UTC calendar date of the upstream commit it pins,
  the tag's commit for a tagged release, read on the public upstream repository. Operators see
  releases newest first by it, so never use the date Dotcore added or built the release.
- Model options (vision, speculative decoding) are what an operator turns on when deploying. Don't
  add a profile that only turns an option on, such as a "with vision" profile: declare the option
  as basic, and size the configuration for every value.
- When one launch recipe needs a configuration per kind of hardware (a build or setting per
  hardware class), list them all in one profile's `configurationIds` instead of a profile per host.
  The [catalog spec](../docs/specs/catalog.md#validating-a-catalog) says what they must share.

- Mark a model `deprecated: true` when a newer catalog model overtakes it at its size. It stays in
  the catalog and a bump never deletes it. Never add it to a recommendation list or size it.
- A deprecated model that a candidate engine release breaks pins its configurations on the current
  default (`pinnedEngineReleaseId`). Say in a plain comment, not a `CHECK`, that the model is
  deprecated and stays on this release, and keep the release in the line's `pinned` list for as
  long as the model uses it. Never unpin it. The
  [catalog spec](../docs/specs/catalog.md#engine-line) says what a pinned deprecated
  configuration validates and deploys on.

## Vision

1. Set `maximumImageCount` for the whole request, including chat history. Aim for the highest
   safe count across the profile's hardware, bindings and supported releases. Check the actual
   processor, template and engine. Never copy a neighbor's limit. To claim a one-image restriction,
   show that one works and two fail because of the count, not the context or request body.
2. Enable vision for the test. Unless restricted to one, compare two pictures across turns.
   Reverse them and check the answer follows the order. Try longer lists of distinct small
   pictures, past 32 when safe. Stop at a proven engine limit or a measured memory, latency
   or quality constraint.
3. If full-size pictures cost too much together, use `maximumTotalPixels` to bound decoding
   without excluding long lists of thumbnails. Preserve the old count times `maximumPixels`.
   Test each limit and their combination, including a large picture mixed with thumbnails:
   some processors spend a minimum number of tokens on every picture.
4. Compare peak memory with the estimates under parallel requests. If a load exceeds the estimate,
   isolate count from size and startup costs. Don't raise a shared limit while evidence is missing
   or a shortfall is unexplained. Report the gap, not an assumed engine restriction.
5. Verify the chosen count directly on the engine and through a fresh Dotcore deployment.
   Check that Dotcore rejects one more without dropping pictures. Explain the bound beside the
   declaration. Record releases, hardware, counts, sizes, results and memory impact in the change
   description.

## Sizing

- Every sized hardware class or binding carries an `evidence` mark; the
  [catalog spec](../docs/specs/catalog.md#sizing) says what it covers. Give the level its source
  supports: `FITTED` when the base and the default launch's context slope were measured on that
  class, `ROUGH` otherwise (copied from another class, derived, a single operating point, or
  unclear).
- Set `date` (`YYYY-MM-DD`) to the day the constants the mark covers were last established: change
  it with a measurement or refit, never with a rename or a move between layers.
- Name `engineReleaseId` on every mark: the catalog release the configuration ran when the constants
  were set, the oldest when terms come from several. It must be a name of the configuration's engine
  line, so a past release stays among the line's `retired` names.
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
  - A memory parameter never shrinks the two estimates' sum there, and a new `FITTED` or
    `VALIDATED` mark there needs `dotc dev telemetry check` to pass on records that read the total
    memory use. The backend's catalog contract tests fail on any entry outside this convention.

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

# Catalog agentic instructions

`catalog/` holds the master catalog: one YAML file per app, engine release, model, hardware class
and recommendation list. The [catalog spec](../docs/specs/catalog.md) says what each declaration
is, and `backend/catalog/` loads and validates them.

Use the `add-app` skill to add an app, the `add-model` skill to add a model and the `bump-engines`
skill to bump an engine. [`engines/AGENTS.md`](../engines/AGENTS.md) says where engine rules live.

## Declarations

- Leave out optional fields you cannot support.
- A model or an app declares its upstream `license`: an SPDX id, and a `termsUrl` to the terms.
  Use `custom` or `LicenseRef-<name>` for non-standard terms; they require the URL. Take it from the
  upstream repository at the pinned version. It is display metadata only.
- Model options (vision, speculative decoding) are what an operator turns on when deploying. Don't
  add a profile that only turns an option on, such as a "with vision" profile: declare the option
  as basic, and size the configuration for every value.
- When one launch recipe needs a configuration per kind of hardware (a build or setting per
  hardware class), list them all in one profile's `configurationIds` instead of a profile per host.
  The [catalog spec](../docs/specs/catalog.md#validating-a-catalog) says what they must share.

## Parameters

- Every parameter bound (length bounds, ranges, accepted values; test fixtures carry no source
  comments) comes from the app, engine or model it describes and names its source in a short YAML
  comment: a constant or argument parser at the pinned version, its docs, or the model's own
  limits. Never pick a cap: an engine with no limit declares no maximum. The one exception is
  Dotcore's context floor, the smallest context minimum, which an engine YAML names as its source
  ([catalog spec](../docs/specs/catalog.md#invariants)).
- The same source rule covers every field of an engine release's `contextBehavior`: cite the
  upstream source file and lines at the pin. Where upstream isn't public, cite our wrapper or
  adapter and mark the field observed. The total context and host cache descriptions say what the
  block declares, in the operator's words.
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

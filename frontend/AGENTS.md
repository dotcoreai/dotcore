# Frontend agentic instructions

The console is a React app built with Vite, Tailwind and shadcn/ui, talking to the backend through
Connect-ES clients generated from `proto/`. `just --list frontend` lists the recipes, and
[`dev/AGENTS.md`](../dev/AGENTS.md) owns the development stack that runs it. These rules cover what
agents get wrong.

## Code map

```
frontend/src/
├── app/              app composition and providers; routes in routes.ts, router in router.tsx
├── features/         product capabilities and their behavior tests
│   ├── api-keys/     the API keys page and its create and revoke dialogs
│   ├── applications/deploy/  the application deploy dialog and its steps
│   ├── chat/decisions/  the console chat's decision draft, controls and answers
│   ├── deployments/  the shared deploy wizard and what deployment dialogs and editors share
│   ├── machines/add-machine/  the add machine dialog, its steps and the fingerprint pattern
│   ├── metrics/inference/  the inference request metrics section and its cards
│   ├── metrics/recent-requests/  the request stats page, its live table and its watch
│   ├── models/       model deployment errors and exposure shared by the subfolders below
│   │   ├── polling/     the shared view of catalog models and live deployments
│   │   ├── profiles/    model and profile rows, compatibility, sizing scenarios, profile tables
│   │   ├── runtime/     engine parameters, size control (context and memory parameters), speculative decoding, launch arguments
│   │   ├── inspector/   the catalog model and model deployment panels and their sections
│   │   ├── catalog/     the model catalog page and its table
│   │   ├── deploy/      the deploy dialog and its steps; memory/ holds its memory preview
│   │   ├── sharing/     model shares: the share dialog, the Shares page and its table
│   │   ├── upstream/    upstream model deployments, including friend's models and their add dialog
│   │   └── deployed/    the models page and a deployment's sidebar and metrics
│   ├── scheduling/   the scheduling page: scheduling rules, their panel and editor
│   └── settings/     the site settings page and model download token controls
├── components/
│   ├── ui/           primitives, from shadcn/ui or shared by several callers
│   └── <name>/       composites shared by several features
├── api/              hand-written Connect-ES transport and API adapters
├── gen/              generated Protobuf-ES code
├── hooks/            shared React hooks
├── panels/           inspector panel state and navigation
├── resource-watch/   live resource data streamed from the server
├── theme/            color scheme and resource colors
├── domain/           pure logic over protobuf types shared by several features
├── lib/              shared utilities with no UI
└── test/             shared Vitest and Testing Library setup, and repository-wide checks
```

- `app/routes.ts` mounts feature pages directly; a feature owns its section's layout route.
- A one-off treatment stays at its call site, not in `components/ui/`.
- A folder imports only from folders before it in this order: `gen`, `lib`, `domain`, `api`,
  `hooks`, `panels`, `resource-watch`, `theme`, `components`, `features`, `app`. `components/` also
  never imports `gen/`. Lint enforces this from the layer list in
  [`eslint.config.mjs`](eslint.config.mjs).
- Logic over protobuf types that several features use goes in `domain/`, not in one of them.
- Files and feature folders never import each other in a loop, tests included.
  [`src/test/import-cycles.test.ts`](src/test/import-cycles.test.ts) enforces it, and its
  allowlist only shrinks: fix a loop by moving the shared code down, never by adding an entry.
- Features and components call `api/` and own no transport or protocol details. Pages, sidebar
  hosts and the console layout get API clients from `useClients()`; hooks and child components take
  them as parameters; tests provide them with [`src/test/render-with-clients.tsx`](src/test/render-with-clients.tsx).
- [`proto/AGENTS.md`](../proto/AGENTS.md) owns regenerating `gen/`.

## Running and checks

- Recipes install the locked dependencies on first use and after `package-lock.json` changes;
  `just frontend::bootstrap` does it up front.
- `just frontend::check` runs the gate (format, lint, tests, build). Run it before completing
  frontend work.
- Run `just frontend::format` or `just frontend::lint-fix` only when their changes will be
  reviewed.
- The gate fails on unused files, dependencies, exports and exported types (`just frontend::knip`,
  configured in [`knip.json`](knip.json)). Fix a finding by deleting the code or dropping its
  `export`; move a helper only tests use to `src/test/`. Never silence a finding with an ignore.
- The stack runs the frontend in `dev` mode (Vite with hot reload) or `nix` mode (the Nix-built
  frontend, copied to `.direnv/dotcore-frontend-nix` at each start: restart the frontend process to
  serve a new build). `DOTCORE_FRONTEND_RUN_MODE` picks it.
- Read endpoints from the environment variables the stack provides; never derive workspace ports
  in frontend code.
- `config.js` is the site's runtime config, generated by
  [`tools/runtime-config.mjs`](tools/runtime-config.mjs) before the server starts. It is untracked:
  change the tool, never the file.
- Never edit `dist/`, `coverage/` or `src/gen/`.
- With the browser tool, never read the response body of a console streaming request
  (`WatchMetrics`, `WatchResources` or any long-lived watch): it never completes and blocks every
  later browser call. Count streams from the request list, and read stream errors in the page or
  the backend logs.

## Tests

- Test files share one environment per worker, so anything a test leaves behind reaches the next
  file. Spies and stubbed globals and env vars are restored after each test; clear other window
  state in [`src/test/setup.ts`](src/test/setup.ts), not per file.
- Replace a project module's export with `vi.spyOn` on its namespace in `beforeEach`, never
  `vi.mock`: another file may already hold the real module. Mock a package from `node_modules`
  only with `vi.resetModules()` and a dynamic `import()` of the module under test.
- Wait for an inspector's opening focus (`waitForInspectorFocus`) before typing into it.
- After a lookup over asynchronously loaded data, call `settleReact()`
  ([`src/test/settle-react.ts`](src/test/settle-react.ts)) before a pointer interaction whose
  listener an effect attaches, such as hovering a tooltip: the lookup can resolve before React runs
  those effects, and the event then finds no listener.
- Create user-event through `setupUser()` ([`src/test/user.ts`](src/test/user.ts)), never
  `userEvent.setup()`; it removes the pause between keystrokes. Wait for results on observable
  state.
- Every UI delay and every retry, poll and reconnect cadence comes from the timing module
  ([`src/lib/timing.ts`](src/lib/timing.ts)), read through `timing()`; never a module or
  component constant. Tests run with its test preset, set in the shared setup, where a steady
  refresh never fires. A test whose behavior depends on a delay or a refresh calls
  `setTiming(productionTiming)` and drives it with fake timers; the shared setup restores the test preset after each test. A fake-timer test that waits
  with `waitFor` or `findBy*` installs its timers with `useFakeTimersWithWaits`
  ([`src/test/fake-timers.ts`](src/test/fake-timers.ts)).
- Fake timers never fake `setInterval`; drive repeating work with chained `setTimeout`. jsdom times
  its animation frames with `setTimeout`, so a frame requested under fake timers would stall every
  later frame in the worker. The shared setup gives each test a fresh jsdom rendering scheduler to
  prevent that.

## Dependencies

- Add packages with `npm install <pkg>` (`--save-dev` for development ones) and shadcn/ui
  components with `npm exec shadcn -- add <component>`. These are the only commands run outside
  `just`.
- Review `package.json` and `package-lock.json` together, then run `just frontend::bootstrap`.
- The Nix build ([`nix/frontend.nix`](../nix/frontend.nix)) reads its dependencies from
  `package-lock.json`. After changing the lockfile, check both builds with `nix build .#frontend`
  and `nix build .#frontend.tests.default`.

## Styling and components

- Check `src/components/` before writing UI. Reuse or extend a primitive or shared composite instead
  of writing a feature-local variant or layering custom CSS over it.
- Generated shadcn/ui primitives are customized in place; review a regenerated diff for local
  changes it replaced.
- Colors and other visual values are shadcn/ui tokens: define the raw value in `:root` and `.dark`,
  and map every one in `@theme inline` so it works as a Tailwind utility. An unmapped token is a
  bug.
- Add a scoped `--console-*` token only when no shadcn/ui token owns the value, with a comment
  saying why. Pointing an existing scoped token at its shadcn/ui owner beats adding a new one.
- Size controls and list rows in primitives with the density utilities (`h-control-*`,
  `h-menu-row*` and their `min-h-` and `size-` forms), never fixed heights, so touch devices get
  larger targets. Map a new or regenerated primitive's sizes onto them. A new density token also
  goes in `DENSITY_SIZE_NAMES` in `src/lib/utils.ts`; `src/test/design-tokens.test.ts` enforces it.
- Small isolated targets get `touch-target` inside their primitive, never in feature code. The
  element must be positioned (`relative` or `absolute`), not clipped by `overflow: hidden` on itself
  or an ancestor within the tap area, free of its own `::after`, and have room around it so
  neighbours keep their taps.
- Never add touch-specific classes (`pointer-coarse:`, `any-pointer-coarse:`) in feature code.
- Set sizes and spacing with Tailwind classes at the call site; the scale takes fractional steps,
  so most pixel values fit. Use an arbitrary value such as `text-[12.5px]` only when the scale
  can't express it, typically type size or line height.
- An input's width follows the length of the value it holds: numbers, sizes and counts get a
  compact box (`Input`'s `length="short"`) with their unit beside it; only long values fill the row.
- Keep a rule in `src/index.css` outside the Tailwind layers only when no utility can express it
  (a sibling combinator, scrollbar styling), with a comment saying why. Never add one to override a
  primitive's own utility: change the primitive.
- Use `cva` for a closed set of named looks, such as button variants. Use `data-*` attributes when
  the variation must reach descendants or reflects runtime state, such as a selected card.

## Behavior

- The model and app deploy dialogs have terminal twins, the `dotc model deploy` and
  `dotc app deploy` wizards (`backend/cli/src/model/wizard/`,
  `backend/cli/src/application/wizard.rs`), which ask the same steps in the same order with the
  same fields and labels. A change to a dialog's steps, their order, field placement or labels
  updates its wizard in the same change, or records in the change why not. Each wizard lists its
  deliberate terminal differences above its `Step` enum.
- Show loading feedback through `useDelayedLoading` (`src/hooks/use-delayed-loading.ts`), so a fast
  read never flashes a loading state. While a refresh is pending, keep the last value on screen and
  switch to the loading look only when the hook says so; never draw from the raw pending flag.
- Draw metric visuals (bar rows, memory rows, history charts) empty at their final size as soon as
  their section mounts, not after the data arrives. Loading feedback only adds text inside them.
- Resource history (charts, range cards) always comes from metrics (`WatchMetrics`). Each kind of
  current deployment figure has one source across the console: VRAM from deployment status
  (`WatchResources`), app CPU and RAM from metrics. Read a new figure from the source its kind
  already uses, never from both.
- Every repeating read needs a stop condition: schedule it with `setTimeout` behind the state or
  open panel that needs it, clear the timer on unmount and dependency change, and pause while the
  page is hidden. Never use an always-on `setInterval` or a poll that outlives what displays its
  data.
- A change of state (an error, a warning, a value the console adjusted, a check in progress) never
  shifts the layout: elements around it keep their size and position. A state may add a tag, icon or
  border only in space already there; never insert a line, box or banner.
- Show every message through the shared pieces in `src/components/ui/`; never a red line under a
  control or a box inserted into the page:
  - On a field: its `FieldMessage` (`Field` `error` or `message`, or combobox `message`); the
    validator names the two or three word tag.
  - Error with no field (rejected deploy, save or action): on the button whose action failed,
    `ActionButton` `error`, or `InspectorActions`' `error` in inspectors; a wizard's
    `submitError` also marks its step. Never drop an error: if its button is gone, it goes on the
    nearest control that remains.
  - `Notice` only for a failed read, in place of the missing content, or a resource's observed
    failure.
  - Loading: `Status` where the content goes. Option that can't be picked: its `reason`. Value
    that follows another: `LinkToggle`.

## UI copy

- Keep labels, counts, notices and empty states short: the fact or the next action, such as
  `5 hidden` or `No profile runs here`. Never repeat what the view already shows, such as the active
  filters, the selected location or the sizing scenario.

## Form validation

Parameter ranges, defaults and accepted values come from the catalog declaration, never from
console constants.

The console holds no context rule. Context bounds, the derived total, overcommitted and its
consequence come from the server's capacity answers; never read an engine release's
`contextBehavior` or branch on the engine kind in context code.

Forms that validate before submit follow this timing, so tabbing through a field never flags it:

- Track the operator's changes with `useDirtyFields` (`src/hooks/use-dirty-fields.ts`). A field
  becomes dirty when the operator changes it, including picking or clearing a selection, and stays
  dirty until the form reopens or resets. A value derived from another field doesn't make it dirty.
- On blur, validate a field only if it is dirty.
- On change, re-validate a field only while it shows an error.
- Never disable Next, Deploy or Save to signal a problem. On press, validate every field of the
  step or form, show all errors, and focus the first invalid field with `focusFirstInvalidField`
  (`src/lib/form-validation.ts`).

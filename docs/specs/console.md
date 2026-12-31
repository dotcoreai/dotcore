# Console

The console is Dotcore's web client, for graphical management and observation of a site. It is
also an inference client for trying routes.

Code: `frontend/` (its `AGENTS.md` holds the code map).

## Capabilities

- Sign in with your account, stay signed in across restarts, and sign out
  ([access](access.md#signing-in)).
- Manage and observe the site, its machines, deployments and routes, through the management API.
- Create, list and revoke API keys for inference ([access](access.md#calling-a-model)).
- Set, replace or remove the site's [Hugging Face token](access.md#secrets) and see whether one
  is configured. Keep the draft only while editing.
- See when the console's connection to the site isn't encrypted, and when site authentication is
  disabled ([security](security.md)).
- See live updates as the site changes.
- Add a machine: start a join, show the command that installs Dotcore if needed and joins, then
  review the joining machine and approve or reject it
  ([access](access.md#joining-a-node)).
- Remove a machine once its deployments are gone, or forget them for a machine that is not
  connected ([sites](sites.md#invariants)).
- Start with a guided Get started page that proposes, for each use case, a model, an app or both
  that can start now on your hardware ([recommendations](recommendations.md)). The console opens
  on it until it's hidden. A use case whose deployment failed opens on that deployment as failed,
  with its logs, and offers to remove it before proposing the deployment again.
- Create, edit and delete scheduling rules that pause idle model deployments and wake them on
  request, or let models that share memory take turns in a swap group. See which of a rule's
  deployments are draining, sleeping or waking. A deployment's own view shows the rules that target
  it, read-only ([scheduling](scheduling.md)).
- Check fit and preview memory before deploying, from the server's capacity answers.
- Explore metric history across machines, devices, deployments and routes, and follow a route's
  recent requests or a deployment's recent attempts live.
- Share a model with a friend's Dotcore site, see and revoke your shares, and add a model a friend
  shares with you ([access](access.md#sharing-a-model)). The share dialog offers the share as a
  command that installs Dotcore if needed and adds it, like the Add machine dialog does for
  joins; the string itself stays available.
- Try inference routes: conversations with chat routes, and typed questions to decision routes
  through a form or the raw request.

## Architecture

```mermaid
flowchart LR
  CON["Console"] -->|"changes, reads, live watches"| API["Management API"]
  OWN["Owning components"] -->|"owner reads, recommendations, verdicts, previews"| API
  CAP["Capacity component"] -->|"node memory projection"| API
  CON -->|"try a route"| INF["Inference API"]
  CON -->|"decision drafts, question sets"| BS["Browser storage"]
```

### Watching the site

```mermaid
sequenceDiagram
  participant CON as Console
  participant API as Management API
  CON->>API: Subscribe to live watches
  loop Each change
    API->>CON: Change, stamped with its aligned interval
  end
```

- The console subscribes to the management API's live watches
  ([README](README.md#managing-the-site)).

### Trying a route

```mermaid
flowchart LR
  CHAT["Console chat: browser session"] -->|"chat or decision request"| INF["Inference API"]
  INF -->|"answer"| CHAT
  CHAT -->|"decision drafts, saved question sets"| BS["Browser storage"]
```

- The chat is an ordinary inference client of the inference API, calling with your session when
  authentication is enabled ([access](access.md#calling-a-model)).
- Conversations last for the browser session. Decision drafts and saved question sets are kept in
  browser storage.

## Components

### Console

#### Responsibilities

- Show one **Insecure** badge before the profile or settings control whenever authentication is
  disabled or the [HTTP warning](security.md#encrypting-connections) applies. Explain each active
  reason on hover, focus or selection. Keep the sign-in warning inside the form.
- Show which routes accept calls without a key. Warn before opening a route and ask for confirmation
  before exposing a friend's model or an upstream that may incur charges, including through fallback.
- Never offer browser setup for a missing administrator. Set it up locally with the site stopped
  ([access](access.md#setting-up-the-administrator)).
- Draw what the server answers: owner reads, capacity verdicts, previews, recommendations and
  metrics.
- Offer one size control for the context and for engine memory parameters. The box holds the size
  with its unit, in the largest unit that shows it exactly, and accepts typed binary suffixes. Chips
  offer round sizes below the field's bound, then the bound itself as the last chip; an empty box
  shows the sized value. Memory sliders end at the largest fit the server answers, and the context
  sliders at the bounds it answers for the dialog's values; clicking a chip sets that value. Where
  the server answers that values are overcommitted, or that the engine can't use more total
  context, the control shows it.
- Place every catalog-declared input by its catalog visibility, never showing a hidden one.
  Advanced inputs stay off the basic path.
- Ask for total context, then parallel requests, then context per request. Total context starts at
  the server's starting value and follows the other two, capped at its largest fit, until you edit
  it. The context per request never goes above a total you set: the total caps its slider and
  presets, a Max chip sets it to the total, and a lower total lowers it.
- Ask for the memory mode above the context fields, offering the modes the server answers for the
  profile on the target, with the server's reason on a mode it doesn't offer, and starting at the
  server's default. In full GPU the total context field and every field the server says the engine
  sizes itself say the engine decides them, an empty context per request shows the value the server
  starts it at or, where it answers none, leaves it to the engine, and what the deployment claims
  shows with the memory preview.
- Under Advanced, offer the engine releases the server answers a profile can run on the target,
  only when there is more than one, in the server's order, each by its version and upstream date,
  marked not sized where the server answers so, starting at the server's pick. Another pick goes with the estimate and the deployment, starts the memory mode and the
  engine parameters over from that release, and shows on the review step and the deployment's
  views. The console never works out which release a configuration runs.
- Place every message by one rule, and never let one shift the layout. Nothing is inserted as a box
  above or below other content.
  - A message on a field is a short tag in the field's label row, using the word the operator sees
    there; the full sentence shows on hover, focus and tap.
  - An error tied to no field, such as a rejected deploy or save, shows on the control whose action
    failed, and in a wizard on its step too. Pressing the control retries.
  - A failed read shows a notice in place of the missing content. A resource's observed failure
    shows with that resource's data.
  - Work in progress shows as a spinner with muted text where the awaited content goes.
  - An option that can't be picked says why in a short tag.
  - A value that follows another until edited shows a link icon saying what it follows.
- Next, Deploy and Save are never disabled. An error (a value invalid against catalog facts) stops
  the move and points at the field. Warnings, including everything from estimates such as fit and
  overcommitted, never stop it, and the review step lists every standing one. In a deploy dialog,
  a message about memory shows with the memory preview. Launch rejections show in the field's
  units.
- Show an overcommitted start on Get started with its consequence.
- Show the server's shared context warning on context per request, at review and in the
  deployment inspector. It never blocks deployment or implies a known total.
- Show a deployment's memory mode, its claim or estimate and the context its engine started with
  on its inspector, all from the server's answers. A started total context below the resolved total
  shows as a warning icon on the total context, with its sentence on hover, focus and tap. A ready
  deployment that holds its claim while running shows its measured use and the claim it can grow to
  as two labeled parts.
- Hide Get started for the whole site once a ready step shows or the operator dismisses it. The
  profile menu still opens the page without changing the choice. The choice is a site-wide console
  setting, read from and updated through the site manager ([sites](sites.md#site-manager)).
- Explain the impact of actions, confirm destructive ones, and show actionable failures
  ([README](README.md#principles)).
- Show how well the catalog sizes each model profile, as the server answers it: a badge on rough
  and not-sized profiles, a per-model roll-up and a Sizing filter with a sized-only preset.
- Hide deprecated models from the model catalog by default behind a visible, removable filter that
  says how many models it hides, and mark a deprecated model with a badge wherever it appears:
  catalog rows, the model inspector and the deploy dialog. Deployments of deprecated models always
  show. The badge reads the live catalog, never a deployment's snapshot.
- Show the catalog's support to the people who maintain it on a maintainer page under Models, in one
  vocabulary, the sizing levels not sized, rough and fitted: the sizing work, each profile on a
  hardware class in work order, grouped as not sized, rough and fitted with their counts, showing
  not sized and rough until the filter changes, with its engine's version and where and when it was
  sized on hover and focus; each engine line with its live releases, newest first, each with its
  role (default, candidate or pinned), how many of the profiles on a hardware class that run it are
  at each level, and each one's level (with where and when it was sized), filtered by engine, role
  and the profiles' sizing level, showing not sized and rough until the filter changes; each model
  as a grid of its profiles against every hardware class, in the class tree's order, each cell the
  profile's sizing level there, marked where it is recommended, repeated muted on the narrower
  classes a wider one covers, and blank where the profile doesn't run, with how many of the model's
  cells are sized; and each declared recommendation list with its entries in order and their levels.
  The sizing and engine views hide deprecated models' rows by default behind the same removable
  filter. The models grid filters by engine and sizing level; the other views by hardware class (related
  classes included), engine, sizing level and recommended. Every view filters through the console's
  usual table controls.
  The hardware class filter shows each class under its wider classes, by the parent the server
  answers for each; cells name the class alone. The page draws the server's support answer and
  holds no ranking, roll-up, status or class rule. A per-browser developer preference shows the
  page and its menu entry; it is off by default.

- Recover from a console failure: a page that cannot render leaves the rest of the console usable
  and says it could not be shown, offering to reload it or go back to the console home. Show the
  failure's technical details behind a disclosure with a copy action, and an address that matches
  no console page as a not-found screen with a way back to the console home.

#### Boundaries

- Owns no product state. Site-wide console settings belong to the site manager, not the console.
- Browser storage holds only per-browser preferences and drafts, never a setting the whole site
  shares.
- Holds no fit, headroom, sizing or starting-value rule ([machines](machines.md)). Each figure has
  one source, so two screens never disagree.
- Holds no context rule: bounds, the derived total, overcommitted and its consequence come from the
  server. It never reads an engine release's context behavior ([catalog](catalog.md#engine-release)).
- Never shows representative or fixture data as infrastructure-backed.
- The chat has no assistant tools, console actions, attachments or saved history
  ([README](README.md#non-goals)).
- Not used for site initialization, creating the administrator, setting a new password,
  destructive recovery or installing Dotcore on the machine that joins ([cli](cli.md)).

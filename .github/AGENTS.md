# GitHub agentic instructions

`.github/` holds the CI workflows and the local action they share; the recipes they run live in
[`ci/`](../ci).

## Workflows

- After editing a workflow or a local action, run `just ci::lint`.
- Start each workflow with a one-line comment saying what it runs and when; workflows have no
  description field.
- Required status checks on `main`:
  - every `CI` job
  - `check commit prefixes`, in `PR commits`
- Renaming a required job, or moving it into a reusable workflow (which prefixes job names),
  blocks every PR until the branch rule is updated.
- `Dependabot auto-merge` merges patch, minor and Nix input updates with no review once the required
  checks pass, so a check dropped from the branch rule no longer protects `main` from them. Major and
  GitHub Actions updates wait for a maintainer.
- `Dependabot retry` reruns failed CI jobs once. If the
  retry fails, `Dependabot fixer` can investigate the
  update and propose a fix on its own pull request.
- A `dotbot-blocked` label means the update needs manual
  attention. To retry the same commit, remove the label
  and rerun the failed CI jobs. A new commit is assessed
  independently.
- Set `DOTBOT_FIX_ENABLED` to `false` to stop automatic
  investigation, or `DOTBOT_FIX_PUBLISH_ENABLED` to
  `false` to investigate without publishing. Manual
  replays never publish.
- The cross-platform task list is in both `ci.yml` and `ci-macos.yml`. Keep them in step with each
  other and with `just ci::check`.
- Reference actions by full version tag (`actions/checkout@v7.0.1`). `.github/workflows/actions.lock`
  records the commit behind each tag, so a moved tag changes nothing until someone relocks.
- Never edit the lockfile by hand. After changing a `uses:` line, in a workflow or a local action, or
  adding a workflow, run `just ci::lock` and commit the lockfile with the change.
- Reference the local action as `$/.github/actions/ci-task`, not `./`, so the lockfile covers the actions
  it uses. `.github/actionlint.yaml` silences actionlint's complaint about that syntax; delete it once a
  release accepts `$/`.
- The `lockfile` job in `CI` does what `just ci::lock-verify` does. A stale lockfile otherwise makes a
  workflow fail to start, with no check on the PR. Its extension version is a manual bump point: raise it
  when you relock.
- All workflows share one 10 GB Actions cache, with the Nix build cache (hestia) in it. Only `main`
  saves cargo caches; keep it that way for any new cache, or PR entries evict the Nix cache. Cargo
  caches hold dependencies only: never cache our own crates, which every run rebuilds. The
  `Cache GC` workflow deletes superseded cargo caches and runs hestia's GC, which also repairs Nix
  paths GitHub evicted. Keep its hestia version equal to the `ci-task` action's.
- Don't add label events to `CI`: each label starts a run, and a skipped run hides the real result
  on the PR. The `ci:macos` label belongs to `CI macOS`.

# App and engine image agentic instructions

These rules cover every image folder, `apps/<app>/` and `engines/<engine>/`. Each folder's own
`AGENTS.md` adds how to update and validate that image. [`engines/AGENTS.md`](../engines/AGENTS.md)
says where engine rules live, and [`nix/AGENTS.md`](../nix/AGENTS.md) owns the image derivation rules
(locks, store records, loaders). `just --list` in a folder shows its recipes, and
[Images](../docs/development/images.md) explains how loads work.

Use the `add-app` skill to add an app or engine image.

## Keep images small

* Add only what the app or engine needs to run, per "Code" in the root [`AGENTS.md`](../AGENTS.md).
* Don't pin what the stored image already fixes: a rebuild where the stored image is unavailable is
  best effort ([Dockerfile images](../docs/development/images.md#dockerfile-images)).

## Forks and pre-releases

* An image, package or catalog release built from a fork, an unmerged pull request or a pre-release
  tag carries a `CHECK` comment (root [`AGENTS.md`](../AGENTS.md), "Code") wherever it is pinned or
  approved: its image derivation, its catalog release and each model or app that uses it.

## Folder docs

What a user reads about an app or engine lives in its section of [`docs/apps.md`](../docs/apps.md)
or [`docs/engines.md`](../docs/engines.md), so users never leave `docs/`. The section says what is
true now, not what changed: when a change makes a bullet false, rewrite or delete it in the same
change, and add one only for something a user needs to know (root [`AGENTS.md`](../AGENTS.md),
"Documentation"). A new app or engine adds its section and table row. Write it as bullets, the
steps to use it first (how to open it, how it reaches the site's models, its login), then what a
user can trip on (where data lives, hardware, known limits). No image sources, catalog paths, build
or update detail.

Every image folder has a short `README.md` for someone browsing the repository, and an `AGENTS.md`
for whoever maintains the image:

```markdown
# <Name> application            (README.md; or: engine)

<One sentence: what it is for, linking the upstream project.>

Using it: [<Name> in the apps guide](../../docs/apps.md#<anchor>).   (or: engines guide)

Maintaining it: [`AGENTS.md`](AGENTS.md).
```

```markdown
# <Name> agentic instructions   (AGENTS.md)

## How it is built
* Optional: pointers to the files that own the build and its behavior, plus gotchas the code
  doesn't make obvious. Point, don't describe.

## Update
1. Steps to move to a new upstream version, ending with the catalog change.

## Validate
1. Automated checks first (`just image-test`, `just backend::test-nvidia`, ...), then manual ones.
```

* Use bullets and numbered steps. Keep app instructions to these sections. Engine folders may
  also need sections for engine-specific constraints, sizing and promotion checks. Keep shared
  release rules in [`engines/AGENTS.md`](../engines/AGENTS.md) and the `bump-engines` skill.
* Recipes stay in the `Justfile`, listed by `just --list`. Detail the code owns stays in the code.

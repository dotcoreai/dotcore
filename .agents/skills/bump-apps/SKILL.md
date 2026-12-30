---
name: bump-apps
description: Check for application updates, bump an existing Dotcore app or qualify a proposed app upgrade through a live deployment.
---

# Application updates

Use one independent change and PR per app. Apps have no candidate stage: the catalog change selects the new image. A draft from [Check for app updates](../../../.github/workflows/check-app-updates.yaml) is a proposal, not evidence that the app works.

## Pick a release

1. Start with `catalog/applications/<app>.yaml`, `apps/<app>/AGENTS.md` and the image definition. Identify the actual upstream commit or registry digest. The catalog can version a wrapper separately, as Hermes does.
2. Search open and closed Dotcore issues and PRs by app name and separately by `app-bump`. Read matching threads, including drafts and maintainer decisions. Respect holds. Recheck an existing proposal against its exact head and current base before continuing it with permission. Don't duplicate or overwrite work. Report failed searches as gaps.
3. Verify the latest stable release against official sources at execution time. Check the intended image variant and each supported platform. Investigate moved tags, missing artifacts or conflicting versions before changing a pin. Skip an already-current app with evidence.
4. Compare intervening releases, advisories and known regressions against the app's startup, login, storage, inference and hardware requirements. Check the license and parameter bounds at the new pin per [catalog rules](../../../catalog/AGENTS.md). Resolve applicable `CHECK` conditions only when the fix shipped. Flag irreversible migrations and use disposable data.

Stop here for a survey. For an automated draft, follow the workflow's narrower permissions and defer runtime checks to local qualification.

## Prepare the image

Follow the app's **Update** steps and [image guide](../../../docs/development/images.md). Check host and Docker disk space separately. Use `just --list apps::<app>` to find the recipes.

* **Registry image:** Run `just apps::<app>::image-lock <reference>` for the verified release. Never hand-edit the lock. Check each platform manifest and config against the registry. Run `image-info` and `image-load` on native hosts and verify the loaded identity.
* **Dockerfile image:** Update the source or base pin. Run `image-store` on native Linux amd64 and arm64 targets. Collect the remote platform entry before another sync and merge only that entry. Repeat both builds if any input changes, including bundled scripts.

## Qualify the change

1. Run the app's `image-test` where available on both architectures. Follow the app's **Validate** section through a real Docker deployment on a development site. Use [hardware-runs](../hardware-runs/SKILL.md) for hardware work. Keep credentials out of logs, screenshots and reports.
2. Verify the user-visible result, not just readiness. For example, check that single and batch downloads refresh the ComfyUI editor. Distinguish restarting a container from replacing it. Exercise first-run login modes on separate fresh data. For inference, confirm the selected route actually receives the request.
3. Fix integration failures and extend the owning checks. Update the catalog version and recheck bindings, readiness and user guidance. Reload the backend and verify a fresh deployment runs the tested image. Repeat affected checks on the final revision.
4. Run `just dev::docker-images-check`, `just dev::catalog-check`, then `just check`. Record results before cleaning up test workloads. Keep failures and missing checks visible. A Mac package evaluation doesn't test Docker Desktop, and simulated inference doesn't test a GPU.

## Hand off

* Report old and new versions, immutable identities, upstream links, relevant changes, per-platform evidence and outstanding risks. Keep an unqualified change in draft. Don't publish images.
* In the handoff and PR, use `Closes #123` on its own line for each fully resolved issue. Use `Refs #123` for partial work and explain what remains. Say when no issue qualifies.
* With permission, label the PR `app-bump` and maintain one progress comment per PR on the existing tracking issue. Link the PR and update that comment as evidence changes. Preserve the assessment and human edits. Without write permission, include the proposed update in the handoff.

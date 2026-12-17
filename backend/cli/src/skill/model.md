# dotc model

A model deployment runs one catalog model, with one of its profiles, on one machine of the site.
Callers reach it through its route: the name they pass as `model` to the OpenAI-compatible API.

## Deploy a model

1. Find the model and where it fits: `dotc model catalog`.
2. Check it: `dotc model deploy <model> --dry-run`. It shows the estimate and what you can set.
3. Deploy it with the same options: `dotc model deploy <model> --yes`.
4. Follow it: `dotc model list`, `dotc model show <deployment>`, `dotc model logs <deployment>`.

`dotc model deploy --help` says how to set values, the node, the profile, the memory mode and the
engine release.

## Rules

- Without a terminal, `deploy` needs `--yes`.
- Waiting (`--wait`, `dotc model wait <deployment>`) always takes a `--timeout`: downloads can take
  hours. A timeout leaves the deployment starting; wait again.
- A dry run exits 0 even when the model doesn't fit: read its verdict.
- The server validates every value and names the one it rejects.

## Remove or pause

`dotc model teardown <deployment> --yes` removes it; `dotc model pause <deployment>` and
`dotc model resume <deployment>` stop and restart it.

## Share a model

A share lets a friend's site call one of your models, an inference route, under a fixed name.

1. `dotc model share create <route> --with <who>` prints the share string once. Hand it to that
   person; nothing can show it again. If it is lost, revoke the share and create a new one.
2. `dotc model share list` shows whether the friend added it (Waiting, Added) and its use.
   `dotc model share revoke <share> --yes` ends it for good; a shared route can't be deleted before.

To use a friend's model, run `dotc model share add <share-string>` with the string they sent;
`dotc model show <deployment>` says why it isn't ready. A share string is a bearer secret: never
write it to files, logs or commits.

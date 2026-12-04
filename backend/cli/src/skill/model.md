# dotc model

A model deployment runs one catalog model, with one of its profiles, on one machine of the site.
Callers reach it through its route: the name they pass as `model` to the OpenAI-compatible API.

## Deploy a model

1. Find the model and where it fits: `dotc model catalog`, or `dotc model catalog <model>` for one
   model. Each profile shows whether it fits each target now.
2. Check it before deploying: `dotc model deploy <model> --dry-run`. It shows the memory estimate
   and lists every parameter with its ID, the value it would take and what it accepts.
3. Deploy it: `dotc model deploy <model> --yes`, with the same choices and `--set` overrides as the
   dry run. It takes the first node where a profile fits, then that node's first fitting profile,
   unless you name them with `--profile` and `--node`.
4. Follow it: `dotc model list`, `dotc model show <deployment>`, `dotc model logs <deployment>`.

## Wait for it

- Deploy and wait in one call: `dotc model deploy <model> --yes --wait --timeout 30m`. Always pass
  `--timeout`; large downloads can take hours.
- Follow an existing deployment: `dotc model wait <deployment> --timeout 30m`.
- Read the exit code: 0 ready, 1 failed, paused, being torn down or removed (stderr says why),
  124 timed out. After 124 the deployment keeps starting; run `wait` again.

Without a terminal, `deploy` needs `--yes`; it never opens its step-by-step prompts.

## Change settings

- Override one value: `dotc model deploy <model> --yes --set context-per-request=32768`. A model
  option's parameter is `--set option.<option-id>.<parameter-id>=<value>`, as the dry run lists it.
- Without `--full-gpu` the server picks the memory mode, and the dry run says which. `--full-gpu`
  lets the engine size itself to the whole memory pool, without context values.
- `--name` sets the display name and `--route` the route name.
- The server validates every value and names the one it rejects; `dotc` checks only that the
  parameter exists and has the right type.

## Read the dry run

`dotc model deploy <model> --dry-run` creates nothing. Add `--yaml` for the request a deploy would
send, the derived values and the server's estimate.

- Exit 0 when the model fits and also when it doesn't: not fitting is advisory, as in the console.
  Read the verdict.
- Non-zero for an invalid override or a launch rejection, with the reason on stderr.

## Remove or pause

`dotc model teardown <deployment> --yes` removes it. `dotc model pause <deployment>` and
`dotc model resume <deployment>` stop and restart it without removing it.

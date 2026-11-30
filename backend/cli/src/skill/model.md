# dotc model

A model deployment runs one catalog model, with one of its profiles, on one machine of the site.
Callers reach it through its route: the name they pass as `model` to the OpenAI-compatible API.

## Deploy a model

1. Find the model and where it fits: `dotc model catalog`, or `dotc model catalog <model>` for one
   model. Each profile shows whether it fits each target now.
2. Deploy it from its starting values: `dotc model deploy <model> --yes`. It takes the first node
   where a profile fits, then that node's first fitting profile, unless you name them with
   `--profile` and `--node`.
3. Follow it: `dotc model list`, `dotc model show <deployment>`, `dotc model logs <deployment>`.

Without a terminal, `deploy` needs `--yes` or a payload file; it never opens its step-by-step
prompts.

## Change settings

- `dotc model template <model>` prints a YAML payload with the starting values. Its comments name
  each parameter ID, what it accepts and the largest value that fits.
- Override one value: `dotc model deploy <model> --yes --set context-per-request=32768`. A model
  option's parameter is `--set option.<option-id>.<parameter-id>=<value>`.
- Or edit the payload: `dotc model template <model> > model.yaml`, change it, then
  `dotc model deploy -f model.yaml --yes`. `-f -` reads stdin.
- The payload is `dotc`'s own input: plain numbers, parameter IDs as keys. `--yaml` output is the
  API's mapping and is not a payload.
- The server validates every value and names the one it rejects; `dotc` checks only that the
  parameter exists and has the right type.

## Check the fit before deploying

`dotc model deploy <model> --dry-run` (with the same `--set` or `-f`) estimates the memory and
creates nothing. Add `--yaml` for the resolved payload, the derived values and the estimate.

- Exit 0 when the model fits and also when it doesn't: not fitting is advisory, as in the console.
  Read the verdict.
- Non-zero for an invalid payload or a launch rejection, with the reason on stderr.

## Remove or pause

`dotc model teardown <deployment> --yes` removes it. `dotc model pause <deployment>` and
`dotc model resume <deployment>` stop and restart it without removing it.

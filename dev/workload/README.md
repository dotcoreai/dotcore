# Standalone workloads

Run one model outside a site deployment. From the repository root, use `just --list dev::workload` to see the recipes.

- **Explore a model:** `just dev::workload::launch` leaves it running for your own requests. Use `just dev::workload::teardown` when you're done.
- **Check chat behavior:** `just dev::workload::measure-chat` sends preset requests one at a time, checks the responses and saves the measurements. Use `measure-chat-pinned` to run with a specific build and catalog.
- **Exercise a workload:** `just dev::workload::experiment` runs planned waves, repeated prompts and conversation edits. Use it to check how a model behaves under load. Configuring several slots alone does not exercise them.
- **Explore other traffic:** `dotc dev workload measure` accepts an external caller for experiments outside the supported fixtures.

See [Controlled development measurements](../../docs/development/README.md#controlled-development-measurements) for remote runs, custom callers and sizing from saved records.

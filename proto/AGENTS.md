# Protocol agentic instructions

`proto/` is the only source of the API contracts between the backend, the console and `dotc`.
`just --list proto` lists the recipes; they wrap Buf, so don't run Buf directly.

## Generated code

- `just proto::generate` regenerates the console's TypeScript in `frontend/src/gen/` (committed),
  then the Rust bindings, which the backend build writes to Cargo's `OUT_DIR` (never committed).
  Never edit either by hand.
- The generators come from the Nix toolchain. To change a generator version, change its Nix pin,
  regenerate, and review the TypeScript diff.

## Writing contracts

- Document each service and each message in one or two lines and each field in one line. A service
  doc says what it is for and who calls it; errors, lifetimes and ordering go on the rpc or message
  that owns them.
- In each file, put services first, then messages from the ones callers use down to their
  dependencies, with enums and helper messages after the messages that use them.
- Group fields by meaning, keep field numbers stable, and put one empty line between fields.
- Dotcore has no deployments to stay compatible with: don't keep compatibility aliases or
  `reserved` names, numbers or ranges.
  - Exception: telemetry records (`dotcore.telemetry.record.v1`) outlive the build that wrote
    them and may leave the machine. From their first upload on, a removed field's name and number
    stay `reserved`, since lines already sent still carry them; until then, delete fields as
    anywhere else. Readers skip fields they don't know, so local lines stay readable.
  - Keep `proto/testdata/telemetry-records.jsonl` covering every line kind: its contract test
    reads each line back and requires the same bytes.
- Keep fast API calls separate from slow or expensive detail. Give an expensive call its own clear
  cost and owner, and state freshness and unavailability explicitly. When a call can partly succeed
  or streams, define what that means in the contract.

## Checks

- Run `just proto::check` (format, lint, build) after changing a contract, then the gates of the
  areas that use it.

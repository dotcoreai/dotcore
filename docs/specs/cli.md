# CLI

`dotc` is Dotcore's command-line client, for local administration and scripted management. The
`dotcore` entry point uses it to run the server.

Code: `backend/cli/`.

## Capabilities

- Initialize and validate a site locally before it starts, then run the server process.
- Add machines to a running site, join a machine from that machine, and remove one, then clean up
  the removed machine from that machine.
- Manage the site on the site manager node's machine without signing in, as the user who owns the
  site folder ([access](access.md#managing-from-the-site-managers-machine)).
- Optionally set up an administrator at site creation or reset. Warn before resetting to an open site.
  ([access](access.md#setting-up-the-administrator)).
- Create, list and revoke API keys for inference ([access](access.md#calling-a-model)).
- Manage model and application deployments, the scheduling rules that pause and wake models, and
  model shares with friends' sites, through the management API, from scripts, checking a model
  deployment's fit, or an application deployment's choices, before creating it.
- Deploy models and apps step by step on a terminal, asking the same choices as the console's deploy
  dialogs.
- Follow a model or application deployment until it runs or fails, showing its start steps, so a
  person or a script knows the outcome of a deploy.
- Start coding agents that use the site's routes, each with a credential limited to inference
  ([access](access.md#credentials)), and run one-off development workloads.
- Let coding agents discover its commands and conventions from the installed binary.
- Complete its commands, options and fixed values in the shell from the installed binary, and the
  IDs of deployments and catalog entries from the running site manager, offering none when it
  doesn't answer quickly.
- Run exclusive administration on a stopped site: node removal when the site manager can't
  start, setting a new administrator password, site reset, site deletion and destructive
  recovery.
- Reclaim a machine's disk from images and shared storage nothing uses
  ([storage](storage.md#machine-cleanup)).
- List the catalog's models, current ones unless asked for all, saying how many
  deprecated models it hid; a model named explicitly always shows. Deploying by name resolves
  deprecated models.
- Show a machine's hardware and the models recommended for it, without a site.
- List the master catalog's sizing work, one row per profile on a hardware class, in the order to
  do it, for maintainers, without a site.

## Architecture

```mermaid
flowchart LR
  CLI["dotc"] -->|"running site, local credential"| API["Management API"] -->|"validate, accept"| OWN["Owning components"]
  CLI -->|"offline initialization, validation"| IN["Site inputs"]
  CLI -->|"node removal, password, reset, destructive recovery"| STOP["Stopped-site administration"]
  CLI -->|"process lifecycle"| SRV["Server process"]
  CLI -->|"join from the machine"| JH["Site manager join handshake"]
  CLI -->|"starts"| AG["Coding agents"] -->|"site's routes"| INF["Inference API"]
```

### Managing a running site

```mermaid
sequenceDiagram
  participant CLI as dotc
  participant API as Management API
  participant OWN as Owning component
  CLI->>API: Change
  API->>OWN: Change
  OWN->>OWN: Validate
  OWN->>API: Accepted or rejected
  API->>CLI: Result
```

- Every change goes through the management API to the owning component, which validates and accepts
  it ([README](README.md#managing-the-site)).
- Adding a machine is one of these changes: `dotc` starts a join on the running site, shows the
  joining machine for your approval, and ends the join if you stop the command
  ([access](access.md#joining-a-node)). On the joining machine, `dotc` starts the node once it
  joins, unless you skip that. Removing a machine is one too: `dotc` shows what the removal
  withdraws for your confirmation, then the site manager removes it
  ([sites](sites.md#invariants)). When the site manager is stopped, removal is the stopped-site
  administration instead.

### Before the site starts

```mermaid
flowchart LR
  CLI["dotc: offline initialization"] -->|"authors"| IN["Site configuration"]
  IN -->|"read at start"| SRV["Server process"]
```

- Offline initialization authors the site's inputs before startup
  ([sites](sites.md#site-configuration)). It's a local CLI step, not a console workflow.

## Components

### dotc

#### Responsibilities

- Run process lifecycle, approved offline initialization and validation, and owner-controlled
  management operations.

#### Boundaries

- Owns no product state. The server accepts or rejects every change.
- Computes no sizing or fit: starting values, derived values, context bounds and placement previews
  come from the owning components ([models](models.md), [machines](machines.md)).
- Runs the stopped-site administration that [sites](sites.md#invariants) defines, and the password
  reset that [access](access.md#setting-up-the-administrator) defines. None of it is a console
  capability.
- Manages a running site only from the site manager node's machine
  ([access](access.md#managing-from-the-site-managers-machine)). Managing from another machine is
  [future direction](access.md#future-direction).

## Open decisions

- Validated site reload, post-start configuration tooling and node binding changes
  ([sites](sites.md#open-decisions)).

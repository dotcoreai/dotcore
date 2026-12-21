# Security

How Dotcore keeps a site's management, models, apps and machines to the people, apps and machines
you allow. It is a capability several components deliver together: the identity and access manager
decides who a caller is and what it may do, and each entry point, the app proxy, the private node
interfaces and the runtime backends enforce it. This page owns the rules that cross them; each
layer's own rules stay on its page.

Code: `backend/core/src/access/` (decisions), `backend/core/src/server/` and
`backend/core/src/router/http/` (enforcement at the entry points), `backend/site/` (node identity).

## Capabilities

- Protect site management and model calls with credentials, or explicitly run without authentication
  ([running without authentication](#running-without-authentication)). Each app that uses models and
  each coding agent gets its own key, limited to inference.
- Share one model with a friend's site without exposing anything else.
- Serve the site over HTTPS, and see when the console's connection isn't encrypted.
- See when site authentication is disabled, in release and development builds.

## Architecture

```mermaid
flowchart LR
  CON["Console"] -->|"session"| MA["Management API"]
  CLI["dotc on the site manager's machine"] -->|"local credential"| MA
  IC["SDKs, apps, coding agents"] -->|"API key or session"| IA["Inference API"]
  RS["Receiving site"] -->|"share token"| SHE["Share entry point"]
  AU["App user"] -->|"Dotcore sign-in"| PX["App proxy"]
  N["Worker node"] <-->|"node identity, exact pins"| PN["Private node interfaces"]
  IAM["Identity and access manager"] -.->|"caller and access, or refused"| MA & IA & SHE & PX
  RB["Runtime backends"] -->|"no platform credentials"| W["Workloads"]
```

- The identity and access manager answers, for every client credential, who the caller is and what
  it may do, or refuses it ([access](access.md#identity-and-access-manager)).
- The management API, the inference API, the share entry point and the app proxy each ask it before
  they act, and enforce its answer.
- Private node interfaces trust only site-issued node identities, checked against exact pins
  ([access](access.md#connecting-nodes)).
- Runtime backends start workloads with only what their intent names
  ([runtime](runtime.md#workloads)).

What Dotcore protects, and from whom:

- **A caller on the network** needs a site-issued credential for management and inference when
  authentication is enabled. When you disable it, those entry points are open to the network.
- **A website open in your browser** can't act with your console session, can't show the console
  inside its own page, and can't reach management or inference on a site without authentication.
- **Code in an app** holds at most its deployment's own key, which reaches inference and nothing
  else.
- **A compromised worker node** holds only its own identity, which reaches only the private
  interfaces its role allows. It is trusted with the workloads placed on it and their secrets, and
  removing the node revokes it ([access](access.md#joining-a-node)).
- **Another user on the site's machines** who doesn't own the site folder can't read the site's
  credentials or use `dotc` on the site. Connecting from the machine itself grants no access;
  explicitly disabling authentication opens management and inference to the network.
- **Another site holding a share** reaches only the one route the share grants
  ([access](access.md#sharing-a-model)).

Each layer, what it enforces, and the page that owns its rules:

| Layer | What it enforces | Rules |
| --- | --- | --- |
| Management | A session of a user who manages the site or the local credential, unless authentication is disabled | [Access: signing in](access.md#signing-in) |
| Inference | An API key or a session, unless authentication is disabled, on every address that serves inference | [Access: calling a model](access.md#calling-a-model) |
| Model shares | A share token, for one route | [Access: sharing a model](access.md#sharing-a-model) |
| App access | Dotcore sign-in at the app proxy; the app's own login, on by default | [Apps: reaching an app](apps.md#reaching-an-app) |
| Node to node | Site-issued node identities, exact pins, joins you approve | [Access: connecting nodes](access.md#connecting-nodes) |
| Workloads | No platform credentials or control-plane access; an app's key reaches inference only | [Runtime: workloads](runtime.md#workloads) |
| Secrets | Who holds each secret, and where it may appear | [Access: secrets](access.md#secrets) |
| Connections | HTTPS when you configure it, and a notice when the console's connection isn't encrypted | [Encrypting connections](#encrypting-connections) |
| Authentication policy | An explicit choice at creation or reset, kept across starts | [Running without authentication](#running-without-authentication) |

What Dotcore trusts, by design:

- **The machine.** Whoever can read the site folder owns the site. Dotcore doesn't protect the site
  folder, or the processes on the site's machines, from someone who controls those machines.
- **People who manage the site.** They can read every secret the site holds and set expert launch
  arguments, which Dotcore doesn't restrict ([models](models.md#resolving-a-deployment)).
- **Worker nodes** with the workloads placed on them and those workloads' secrets.
- **Apps' keys.** An app's key exists in clear wherever its other secrets do: in its
  deployment, on its hosting node and in its workload.
- **The network, when authentication is disabled.** Others on the network can manage the site and
  call its models.

### Encrypting connections

```mermaid
flowchart LR
  CL["Console, dotc, SDKs, apps"] -->|"HTTPS when configured"| EP["Site entry points"]
  CFG["Your certificate configuration"] -->|"loaded at start"| EP
  N["Worker nodes"] <-->|"always encrypted, mutually authenticated"| PN["Private node interfaces"]
  RS["Receiving site"] -->|"always encrypted tunnel"| SHE["Share entry point"]
```

- A site serves its entry points over plain HTTP until you give it certificate configuration: a
  certificate you own, or one obtained for a hostname you name. It then serves the console, the
  management API and the inference API over HTTPS.
- Configuration that can't be loaded stops the site's start with its reason. The site never falls
  back to plain HTTP on its own.
- With HTTPS on, no network entry point accepts a credential over plain HTTP.
- `dotc`, the console and deployed apps work over HTTPS. The console warns about HTTP except on
  localhost, loopback addresses and names under `*.ts.net`. These exceptions only affect the warning.
  A hostname does not prove the connection uses an encrypted tunnel and never grants access.
- Private node connections and the share tunnel are always encrypted, whatever the entry points
  use.
- Development sites stay on plain HTTP.

### Running without authentication

```mermaid
flowchart TB
  SETUP["Site creation or reset"] -->|"explicit no-auth choice"| OPEN["Authentication disabled"]
  SETUP -->|"administrator"| PROTECTED["Authentication enabled"]
  OPEN --> CALL{"Management or inference call"}
  CALL -->|"no credential"| ALLOW["Allowed"]
  CALL -->|"invalid credential or foreign host or origin"| REFUSE["Refused"]
  PROTECTED --> START{"Administrator usable?"}
  START -->|"no"| REFUSE
  START -->|"yes"| RUN["Start protected"]
  OPEN -->|"stopped local administrator setup"| PROTECTED
```

- Authentication is disabled only by an explicit choice at site creation or reset. The choice is
  durable and applies in release and development builds. A missing or broken account never makes
  that choice ([access](access.md#setting-up-the-administrator)).
- Management and inference calls without credentials are allowed when authentication is disabled.
  A supplied invalid credential is still refused. Private node interfaces and model shares retain
  their own trust rules; app login policy is separate ([apps](apps.md#apps-controller)).
- When authentication is disabled, management and inference accept calls only for the site's own
  hosts and origins, so a web page in another origin can't reach them.
- The console always shows when authentication is disabled, and the server warns when it starts.

## Invariants

- **Fail closed.** An entry point admits a call only on the identity and access manager's answer.
  Unless authentication is explicitly disabled for management and inference, anything no rule names
  is refused unless the caller holds the strongest credential that entry point accepts.
- **An address never grants access**, loopback included. A loopback connection can come from a
  tunnel, another site or another user's process. Addresses only slow down repeated failed sign-ins.
- **Bearer credentials, never cookies**, for the console, the management API and the inference API.
  Browsers share a host's cookies across its ports, so an app on the same host could use or receive
  a console session, and other websites could send them with requests. The cost is that a script in
  the console can read its session, so the console loads only its own code and never runs inside
  another site's page.
- **No credential leaves for elsewhere.** An app never receives a console or management credential.
  The inference API never passes a caller's credential to an engine, a peer node or an upstream
  endpoint, and never logs it. Where a saved upstream credential may go is in
  [models](models.md#upstream-deployment).
- **Credentials never travel as command arguments**, which other users on the machine can read.
  Passwords come from a prompt or standard input, and other credentials from files or the
  environment.
- **Bounded before authenticated.** Every entry point, the private node interfaces included, limits
  the connections, time and bytes a caller can hold before it is authenticated, so unauthenticated
  callers can't exhaust it. Long answers and slow model starts still work.

## Future direction

- Managing a site from another machine, with management API keys over HTTPS
  ([access](access.md#future-direction)).

## Open decisions

- How a site gets a certificate beyond your own configuration: guided options such as certificate
  files, a tailnet or a generated authority.
- How app workloads and SDKs trust a certificate authority the site generates.

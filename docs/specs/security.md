# Security

How Dotcore keeps a site's management, models, apps and machines to the people, apps and machines
you allow. It is a capability several components deliver together: the identity and access manager
decides who a caller is and what it may do, and each entry point, the app proxy, the private node
interfaces and the runtime backends enforce it. This page owns the rules that cross them; each
layer's own rules stay on its page.

Code: `backend/core/src/access/` (decisions), `backend/core/src/server/` and
`backend/core/src/router/http/` (enforcement at the entry points), `backend/site/` (node identity).

## Capabilities

- Choose whether to protect site management and model calls with credentials
  ([running without authentication](#running-without-authentication)). Each app that uses models and
  each coding agent gets its own key, limited to inference.
- Share one model with a friend's site without exposing anything else.
- Reach the site over HTTPS through a proxy you run, and see when the console's connection isn't
  encrypted.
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

- **A caller on the network** needs a site-issued credential on a protected site, except for
  [routes you open](access.md#calling-a-model). On an open site anyone can manage it and use models.
- **A website open in your browser** can't act with your console session, embed the console or
  manage an open site. Anonymous inference has a narrower guarantee, described below.
- **Code in an app** holds at most its deployment's own key, which reaches inference and nothing
  else.
- **Other containers on a Linux machine**, engines included, can't call an engine running in Docker
  directly ([runtime](runtime.md#runtime-backends)).
- **A compromised worker node** holds only its own identity, which reaches only the private
  interfaces its role allows. It is trusted with the workloads placed on it and their secrets, and
  removing the node revokes it ([access](access.md#joining-a-node)).
- **Another user on the site's machines** who doesn't own the site folder can't read the site's
  credentials. A local connection grants no special access. On an open site, anyone who can
  reach it can manage it and call models.
- **Another site holding a share** reaches only the one route the share grants
  ([access](access.md#sharing-a-model)).

Each layer, what it enforces, and the page that owns its rules:

| Layer | What it enforces | Rules |
| --- | --- | --- |
| Management | A session of a user who manages the site or the local credential, unless authentication is disabled | [Access: signing in](access.md#signing-in) |
| Inference | A key or session except on open routes or open sites | [Access: calling a model](access.md#calling-a-model) |
| Model shares | A share token, for one route | [Access: sharing a model](access.md#sharing-a-model) |
| App access | Dotcore sign-in at the app proxy; the app's own login, on by default | [Apps: reaching an app](apps.md#reaching-an-app) |
| Node to node | Site-issued node identities, exact pins, joins you approve | [Access: connecting nodes](access.md#connecting-nodes) |
| Workloads | No platform credentials or control-plane access; an app's key reaches inference only | [Runtime: workloads](runtime.md#workloads) |
| Secrets | Who holds each secret, and where it may appear | [Access: secrets](access.md#secrets) |
| Connections | Encrypted private node connections and share tunnels, and a notice when the console's connection isn't encrypted | [Encrypting connections](#encrypting-connections) |
| Authentication policy | Saved at creation or reset, kept across starts | [Running without authentication](#running-without-authentication) |

What Dotcore trusts, by design:

- **The machine.** Whoever can read the site folder owns the site. Dotcore doesn't protect the site
  folder, or the processes on the site's machines, from someone who controls those machines.
- **Programs running on the site's machines.** Engines ask for no key, so a program on the same
  machine can call them directly, without a site credential, whichever user runs it.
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
  CL["Console, SDKs"] -->|"HTTP"| EP["Site entry points"]
  CL -->|"HTTPS"| OP["Your own proxy"] -->|"HTTP"| EP
  N["Worker nodes"] <-->|"always encrypted, mutually authenticated"| PN["Private node interfaces"]
  RS["Receiving site"] -->|"always encrypted tunnel"| SHE["Share entry point"]
```

- A site serves the console, the management API and the inference API over plain HTTP. Dotcore never
  obtains, generates or loads certificates for them.
- For HTTPS, you run your own proxy in front of the site. You own its certificates, and you keep the
  site's plain HTTP addresses off networks you don't trust.
- The console warns about HTTP except on localhost, loopback addresses and names under `*.ts.net`.
  These exceptions only affect the warning. A hostname does not prove the connection uses an
  encrypted tunnel and never grants access.
- Private node connections and the share tunnel are always encrypted, whatever the entry points
  use.

### Running without authentication

```mermaid
flowchart TB
  SETUP["Site creation or reset"] -->|"default"| OPEN["Authentication disabled"]
  SETUP -->|"administrator"| PROTECTED["Authentication enabled"]
  OPEN --> CALL{"Ordinary call without credentials"}
  CALL -->|"inference"| ALLOW["Allowed"]
  CALL -->|"management"| ADDRESS{"Site address?"}
  ADDRESS -->|"yes"| ALLOW
  ADDRESS -->|"no"| REFUSE["Refused"]
  OPEN -->|"invalid credential"| REFUSE
  PROTECTED --> START{"Administrator usable?"}
  START -->|"no"| REFUSE
  START -->|"yes"| RUN["Start protected"]
  OPEN -->|"stopped local administrator setup"| PROTECTED
```

- Only a saved open policy permits anonymous access. A missing or broken account never grants it
  ([access](access.md#setting-up-the-administrator)).
- Ordinary management and inference calls may omit credentials when authentication is disabled.
  A supplied invalid credential is still refused. Issuing a local coding agent's credential still
  requires the [local management credential](access.md#managing-from-the-site-managers-machine).
  Private node interfaces and model shares keep their own trust rules. App login policy is separate
  ([apps](apps.md#apps-controller)).
- When authentication is disabled, management accepts calls only for the site's own
  hosts and origins. The manager can add exact external addresses served by a reverse proxy at
  startup. These do not grant cross-origin browser access or become local credential destinations.
  Where the browser origin is checked, it must match the proxy address used. Without an origin,
  only the host and port can be checked. The proxy enforces HTTPS. Forwarded headers never grant trust.
- Ordinary inference does not restrict hostnames or browser origins. Inference POSTs require
  JSON and Dotcore does not grant cross-origin browser access. This prevents simple cross-site
  submissions, not DNS rebinding. A website that becomes same-origin can use anonymous routes,
  even on a protected site.
- The console always shows when authentication is disabled, and the server warns when it starts.

## Invariants

- **Fail closed.** An entry point admits a call only on the identity and access manager's answer.
  Unless authentication is disabled for management and inference, anything no rule names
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
- **Credentials stay out of command arguments** except for the [share string](access.md#sharing-a-model)
  when adding a friend's model, including during installation. Passing the string as an argument
  can leave it in shell history and expose it to other users on the machine through the process
  list while the command runs.
  Join tokens never travel as arguments. They come from a prompt or file, passwords from a prompt
  or standard input, and other credentials from files or the environment.
- **Bounded before authenticated.** Every entry point, the private node interfaces included, limits
  the connections, time and bytes a caller can hold before it is authenticated, so unauthenticated
  callers can't exhaust it or keep valid ones out. Long answers, slow model starts and open console
  streams still work. The web server in front of the console, management and inference limits the
  time and size of a request's headers, but can't limit the number of connections.

## Future direction

- Managing a site from another machine, with management API keys over an encrypted connection
  ([access](access.md#future-direction)).

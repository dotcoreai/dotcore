# Access

Who can do what, how machines trust each other, how secrets are held, and what stays local. The
identity and access manager owns identity and access policy. The cloud connector and the metering
and entitlement manager own the site's link to Dotcore's services and its local accounting.

Code: the identity and access manager in `backend/core/src/access/`, which also holds model shares,
node identity and enrollment in `backend/site/`, listeners in `backend/core/src/server/`, and site
tunnels in `backend/core/src/site_sharing/`.

## Capabilities

- Keep management access, inference consumption and app access separate.
- Sign in to the console with your account, stay signed in across restarts, and sign out
  ([signing in](#signing-in)).
- Manage the site with `dotc` on the site manager node's machine without signing in, as the user who
  owns the site folder
  ([managing from the site manager's machine](#managing-from-the-site-managers-machine)).
- Create the administrator on the machine during setup, and set a new password there with the site
  stopped ([setting up the administrator](#setting-up-the-administrator)).
- Create, name, list and revoke API keys for inference, and give each app and coding agent its own
  ([calling a model](#calling-a-model)).
- Share one model with a friend's Dotcore site, with no port forwarding or account on either side,
  see when it was used, and revoke it ([sharing a model](#sharing-a-model)).
- See entitlement and usage, with where each number comes from and what enforces it.
- Join a machine to a site with your approval, and remove it.
- Re-scan an existing machine and replace its complete target set with your approval, keeping its
  identity, trust, addresses, deployments and routes
  ([re-scanning a node's targets](#re-scanning-a-nodes-targets)).
- Keep the site fully local, or connect it to Dotcore's services for remote management.

## Architecture

```mermaid
flowchart LR
  MC["Management client"] -->|"session or local credential"| MA["Management API"]
  IC["Inference client"] -->|"API key or session"| IA["Inference API"]
  AU["App user"] --> PX["App proxy"]
  RS["Receiving site"] -->|"share token"| SHE["Share entry point"]
  IAM["Identity and access manager"] -.->|"authentication, authorization decisions"| MA & IA & PX & SHE
  ME["Metering and entitlement manager"] -.->|"entitlement decisions"| SE["Serving and enforcement"]
  N["Joining node"] -->|"join token, own key"| SM["Site manager"]
  SM -->|"site-issued node identity"| N
  CC["Cloud connector"] <-->|"remote management"| DS["Dotcore services"]
```

- The identity and access manager owns identities, roles, sessions and access policy. It gives the
  entry points and the app proxy their authentication and authorization decisions. The rules that
  cross every layer, and what Dotcore trusts, are in [security](security.md).
- The metering and entitlement manager owns local entitlement policy and usage and request
  accounting. Serving and enforcement consume its decisions.
- The cloud connector provides controlled remote-management connectivity to Dotcore's services. It
  owns no product state and never overrides local owners.
- The site manager issues a joining node's identity ([sites](sites.md)).
- Another Dotcore site calls the one route a model share grants it through the share entry point
  ([sharing a model](#sharing-a-model)).

### Signing in

```mermaid
sequenceDiagram
  actor OP as You
  participant CON as Console
  participant API as Management API
  participant IAM as Identity and access manager
  CON->>API: Sign-in status
  API->>CON: Signed in or not, authentication enabled or disabled
  OP->>CON: Username and password
  CON->>API: Sign in
  API->>IAM: Check the password
  IAM->>CON: Session, or refused
  CON->>API: Any other call, with the session
  API->>IAM: Who is this caller?
  IAM->>API: User and access, or refused
```

- With authentication enabled, reading the sign-in status and signing in are the management API's
  only public calls. Every other call needs a credential that manages the site: a session of a user
  who manages it, or the [local credential](#managing-from-the-site-managers-machine). An API key
  never manages the site. When authentication is disabled, ordinary management calls may omit a
  credential ([security](security.md#running-without-authentication)). Issuing a local coding agent's
  credential always requires the local management credential.
- Management access depends on the site's policy and the caller's credentials, not the hostname
  or browser origin. A proxy does not establish the caller's identity.
- The sign-in status says whether you are signed in and whether authentication is disabled. It never
  reveals a username or reports development mode or a missing administrator.
- A wrong username and a wrong password get the same answer, with the same work behind it.
- Repeated failed sign-ins slow down sign-in from their source only, so a stranger can't lock you
  out.
- A session lasts across server restarts. It ends when you sign out, when it has been idle too long,
  when it reaches its maximum age, or when the password is reset.

### Managing from the site manager's machine

```mermaid
sequenceDiagram
  participant SRV as Site manager process
  participant F as Site folder
  participant CLI as dotc, run by the folder's owner
  participant API as Management API
  SRV->>F: New local credential, with the addresses it listens on
  CLI->>F: Read the credential and its addresses
  CLI->>API: Call with the credential, only to a recorded address
  API->>CLI: Result
  SRV->>F: Remove the credential on a clean stop
```

The local credential lets `dotc` manage the site from the site manager node's machine without
signing in.

- It manages the site, like a session. The site manager process makes a new one at each start,
  records with it the addresses it listens on, and removes it when it stops cleanly.
- Only the user who owns the site folder can read it. For anyone else, `dotc` says that only the
  site's owner can use it on the site, on its machine.
- `dotc` sends it only to an address the site recorded with it. A loopback address proves nothing:
  a tunnel, another site or another user's process may hold the port.
- Coding agents that `dotc` starts get their own credential, limited to inference
  ([credentials](#credentials)).

### Setting up the administrator

```mermaid
sequenceDiagram
  actor OP as You, on the machine
  participant CLI as dotc
  participant ST as Access store
  alt Authentication requested
    OP->>CLI: Protected setup
    CLI->>OP: Ask for administrator credentials or read the supplied password
    CLI->>ST: Administrator and password hash
  else Default setup
    CLI->>ST: Save open access
  end
  Note over OP,ST: Later, with the site stopped
  OP->>CLI: Set a new password
  opt Missing or broken administrator account
    CLI->>OP: Warn about losing user API keys
    CLI->>ST: Revoke the previous user's keys
  end
  CLI->>ST: New password hash, every session ended
```

- Creation and reset save an open site unless you request authentication. Protected setup creates
  the first administrator. Guided setup asks for a password and scripted setup reads it from standard
  input. Restarts and upgrades keep the saved policy in release and development builds.
- On a stopped site without a saved policy, the local operator can explicitly save an open
  policy instead of creating an administrator. This choice is unavailable when account data
  is invalid or user keys require recovery. Unattended startup never assumes open access.
- When you explicitly request a protected launch, Dotcore refuses to start an existing open site.
  It directs you to enable sign-in locally instead of changing the saved policy.
- A protected site refuses to start if the administrator is missing or its account is broken. An
  absent or broken account never grants access or disables authentication. No account is created or
  claimed through the network.
- Only explicit local administration on the manager machine can repair a broken account.
  It requires exclusive control of the stopped site. On a running site it changes nothing and
  asks you to stop the site first. Unsafe or unreadable storage blocks repair.
- Setting a password enables authentication, ends every session and keeps the site and its
  deployments. A password change keeps the administrator's identity and API keys.
- Recreating a missing or broken account gives the administrator a new identity. The site warns
  you before revoking the previous user's API keys. The new account cannot take effect until
  those revocations and the end of all sessions are durable. App keys and site keys created
  without a user are unaffected.
- What a site reset removes is in [sites](sites.md#invariants).

### Calling a model

```mermaid
sequenceDiagram
  participant C as Inference client
  participant IA as Inference API
  participant IAM as Identity and access manager
  participant R as Inference router
  C->>IA: Request, with credentials when required
  IA->>IAM: Who is this caller?
  alt Accepted
    IAM->>IA: Caller, inference access
    IA->>R: Request, without the caller's credential
    R->>C: Answer streams back
  else Refused
    IA->>C: Unauthorized, in the API's own error format
  end
```

- On a protected site, every inference address requires an API key or console session unless you
  explicitly open the route. Without credentials, discovery lists only open routes. With no open
  routes, even discovery requires credentials. [Open sites](security.md#running-without-authentication)
  allow anonymous calls to every route. The same rules apply at every reachable address,
  whether clients connect directly or through a proxy.
- An empty authorization header, an empty Bearer token or a Bearer token that doesn't verify
  gives only the same access as no credential. Reject ambiguous headers and unsupported schemes.
  Where anonymous calls are possible, limit their time, size and concurrency while reading the
  requested model. Check access to the resolved route before waiting, waking models or contacting
  another site. Closing anonymous access ends anonymous waits and streams.
- An API key works only at the inference API, and a share token only at the share entry point.
- You create, name, list and revoke API keys from the console or `dotc`. A key is shown once, when
  it's created.
- Each app deployment that uses the site's models, and each coding agent `dotc` starts, calls with
  its own credential ([credentials](#credentials)).

### Joining a node

```mermaid
sequenceDiagram
  participant N as Joining node
  participant SM as Site manager handshake
  participant SA as Site authority
  participant API as Management API
  actor OP as You
  OP->>API: Start a join
  API->>OP: Join token
  N->>N: Generate own key, listen on its private port
  N->>SM: Handshake with the join token, on the private port
  SM->>N: Dial back the host and private port to record
  N-->>SM: Prove its key
  SM->>API: Proposal to review
  OP->>API: Approve
  API->>SA: Approve
  SA->>N: Node identity
  SA->>SA: Record membership, pin
```

- Site machine trust is established before a worker enrolls. Each provisioned node, the site manager
  included, holds its own site-issued node identity. The site signing key is separate and held only
  by the site manager.
- A node joins a running site through a handshake hosted by the site manager on its private port,
  with no extra port to open. You start the join from the console or `dotc`, which return the join
  token. The node generates its own key and authenticates the site and its site manager with that
  short-lived, enrollment-only join token.
- The console gives you one command to install and join or just join. It supplies the token through
  the command's environment. The joining machine also accepts a private file or a hidden prompt.
  A token the site manager refuses can be replaced without installing again.
- The private port accepts connections without a site identity for the join handshake only, since
  the joining node has none yet. Only the site manager's port accepts them. Their requests reach
  nothing else and are refused when no join is active. They are limited in number, and closed when
  they go too long without a join request, whatever else they send. A wrong join secret closes its
  connection and counts against no join.
- Before you approve, the site manager dials back the host and private port the join will record
  and requires the answer to prove the joining node's key. If it cannot reach the node there, or
  another key answers, the join fails with nothing issued or recorded. A node behind NAT must have
  that port forwarded while it joins. The token allows a few failed dial-backs, so a corrected
  retry works.
- The site manager issues the node's identity only after you approve through the management API,
  from the console or `dotc`, after seeing the node's name, host and targets. The approver and
  the joining machine show the same key fingerprint and fingerprint pattern, so you can match them
  before approving. A rejected or failed join records nothing and leaves the token usable for a
  corrected retry.
- Membership is persist-or-reject: the site manager signs the node's identity into the offer it
  sends after approval, but trusts the node's pin and confirms its commit only once the pin and
  membership are recorded durably. The new node's connections are then accepted without a restart.
  If recording fails, the join fails, nothing is recorded, and the node's identity is never
  trusted.
- Starting, approving or rejecting a join is a management call, subject to the site's management
  access policy ([signing in](#signing-in)).
- Join tokens never authorize runtime traffic.
- Removing a node withdraws its membership and pin together. A removed node's identity no longer
  authenticates, even while its certificate is valid under the site's certificate authority. On a
  running site, the site manager trusts the node's pin until the removal is recorded durably, then
  closes the node's open connections at once and tells the node, when it connects again, that it
  is no longer a member.
- A removed node can't join again with its folder. You clean the machine, then join it with a new
  token.
- A node with an intact folder joins a running site again by proving its pinned identity. Only its addresses change, and the dial-back checks the new ones the same way.
- Joining never carries a target change: a node's targets change only by a [re-scan](#re-scanning-a-nodes-targets), which keeps its identity, trust and addresses.

### Re-scanning a node's targets

```mermaid
sequenceDiagram
  participant OP as You
  participant W as Affected node
  participant API as Management API
  participant SM as Site manager
  OP->>API: Start a re-scan for the node
  API->>OP: Command to run on the node
  OP->>W: Run the re-scan on the node
  W->>W: Re-read the node folder and scan its capabilities
  W->>SM: Propose the whole replacement target set
  SM->>API: Proposal to review
  OP->>API: Approve the exact change
  SM->>SM: Re-check the pin, the base and the replacement
  SM->>SM: Commit the replacement durably
  SM->>W: Committed projection
  W->>W: Install the projection atomically before serving
  OP->>W: Start the node again
```

You run the re-scan on the affected node, which scans its own capabilities; the manager never
scans a remote node.

- Worker path: the node scans, proposes the whole replacement target set and installs what the
  manager commits. The manager verifies the node's pinned identity, derives the node's current
  state itself and validates the whole site. It refuses a change that would remove or change a
  target with a deployment, including one pending teardown, and names the blocking deployments;
  you are asked only about a change that passes. You review the exact node, what changes and the
  restart instruction, and approve once. The manager commits the replacement durably before the
  node installs it, and the node validates it before it serves.
- Manager path: the re-scan runs on the manager node's machine while the site is stopped. You
  review and confirm the change in the terminal, and the site records it with no join and no new
  connection.
- On both paths you start the node again before it serves under the replacement; the command tells
  you so after the replacement is recorded. There is no automatic restart and no live reload. A
  re-scan that finds nothing to change writes nothing and needs no restart.
- Your approval is bound to the node's identity, its current state and the exact replacement. The
  manager re-checks all three when it commits, and a stale state, a mismatch or a wrong identity
  fails closed and records nothing. The approval owns the commit: once approved, the commit runs to
  a recorded outcome even if the node's connection drops. A lost acknowledgement fails closed, and
  the recorded declaration decides: a node whose folder lags what the site already declares gets
  that declaration when it proposes it again, without an open re-scan or a new approval, since
  nothing on the site changes. A recorded replacement is never rolled back.
- Scan scope: the node looks for every capability its host offers, not only the ones it declares,
  so a capability gained since it was declared, such as Docker on a Mac set up without it, adds its
  targets. A declared capability the host no longer offers keeps its targets, which report
  unavailable; the scan never removes them. A kind of workload the node runs simulated stays
  simulated: the scan adds no real capability of that kind beside it. A capability that is present but unusable, such as a Docker daemon that doesn't
  answer, is reported with its reason before you confirm. An absent Docker is named once when the
  node has no Docker target; other absent capabilities are silent.
- NVIDIA GPUs are your choice. The scan starts from the GPUs the node already uses, offers the
  others as new and unchecked, and builds targets only for the GPUs you pick. A node that declares
  no NVIDIA GPU yet starts from every GPU the machine offers. A GPU the machine no longer reports
  keeps its target. The node's application target holds the GPUs its models run on, so changing the
  GPU set changes it too, and is refused while an application is deployed there.
- One re-scan answers a node at a time. Starting a new one cancels the node's re-scan that is
  still pending, including a proposal under review; one whose approved replacement is being
  recorded refuses the start until it ends.
- A target stays unchanged when only its display name differs. How the rest is classified is in
  [machines](machines.md#execution-target).
- An unreachable Docker application target stays declared and reports unavailable
  ([runtime](runtime.md#runtime-backends)); the outage never blocks the restart.
  Failing closed is for invalid or stale proposals, never for a live outage.
- The console reuses the machines and approval surface, and the command runs in a terminal on the
  affected node. No console runs on worker nodes.
- Failures cross the private connection and the management API as safe messages: refusals the
  operator can act on keep their reason, and internal causes are logged, never sent.

### Connecting nodes

```mermaid
flowchart TB
  CL["Console and inference clients"] -->|"recorded node host only"| ENTRY
  subgraph SMN["Site manager node"]
    ENTRY["Network entry points"]
    SM["Site manager"]
    RTR["Inference router"]
  end
  subgraph WN["Worker node"]
    NODE["Private node interfaces"]
  end
  NODE -->|"node control stream"| SM
  RTR -->|"peer inference dispatch"| NODE
  SM -->|"diagnostic reads"| NODE
  SA["Site authority: hosts, pins, authorization"] -.-> SM
  SA -.-> NODE
```

- Private node connections need a valid site-local node identity, exact peer pins, and directional
  authorization derived from the site's authority and trusted bootstrap policy, not a
  site-manager-specific certificate type. This holds even when the site has no workers. The one
  exception is the join handshake, which accepts a node that has no identity yet and checks its join
  token instead ([joining a node](#joining-a-node)).
- The node control stream, peer inference dispatch, and deployment and backend diagnostic reads are
  authenticated private interfaces, not public node entry points. No remote caller may present the
  receiving node's identity.
- The site manager records, per node, the host (IP address or DNS name) the site manager reaches it
  at, and the host it reaches the site manager at. The node using a host resolves it, including on
  behalf of its workloads. Peer authentication depends on neither the dialed address nor addresses
  in certificates.
- The site manager's network entry points (console and inference) listen by default only on its
  recorded node host, never on every interface. Listening elsewhere takes an address the operator
  names.
- Site reset rotates trust, so previously issued worker credentials can't authenticate with the new
  site manager.

### Sharing a model

```mermaid
sequenceDiagram
  actor OP as You
  participant API as Management API
  participant IAM as Identity and access manager
  actor F as Friend
  participant RS as Receiving site
  participant SHE as Share entry point
  participant R as Inference router
  OP->>API: Share a route, for whom
  API->>IAM: Create the model share
  IAM->>OP: Share string, shown once
  OP->>F: Send the share string
  F->>RS: Add a model from the share string
  RS->>SHE: Request with the share token, over tailcat
  SHE->>IAM: Which route does this token allow?
  IAM->>SHE: One route identity, or none
  SHE->>R: Request for that route identity
  R->>RS: Answer streams back
```

You create a model share for one of your routes and send its share string to a friend. Their site,
the receiving site, adds it as a friend's model ([models](models.md#adding-a-friends-model)).
Neither site trusts the other's machines or runs workloads there.

- A model share grants one route, held by its identity, so it follows the route's members, renames
  and scheduling rules. The name the receiving site calls it by is fixed when you create the share,
  and is the route's own name unless you pick another. The share also names who it's for.
- Only a route whose members all run on your own machines can be shared. While a route has an
  active share, the site refuses to delete it or add an upstream member to it, and names the share:
  you revoke the share first. A share's requests never reach an upstream endpoint.
- The share string holds everything the receiving site needs: your site's tailcat address, the
  share token, the shared name and who it's from. It's a bearer secret: anyone who holds it can use
  the share until you revoke it. You see it once, when you create the share.
- You may send the friend the share as one install command: it installs Dotcore if they have none,
  then adds the share. The command holds the share string, so the string also sits in their shell
  history and, while the install runs, in the process list. Send it privately, as you would the
  string.
- The share token is an inference client credential. The identity and access manager owns model
  shares and answers one decision for the share entry point: the one route identity a token allows,
  or none. The share entry point checks the token before it reads a request's body.
- Revoking is terminal and applies from the next request.
- The share entry point serves only what the inference page allows through a share
  ([serving a shared route](inference.md#serving-a-shared-route)). It never reaches the
  management API, the console, app access, private node interfaces or any route the token doesn't
  allow. Every other name or path gets the same not-found answer, so a share reveals nothing else
  the site runs.
- The share entry point has its own connections and limits, apart from the public inference API.
  Each share limits chat and model discovery separately. Chat also has a site-wide limit, so busy
  chats alone leave room for discovery. Requests over a request limit are told to retry later.
- Before its token is checked, a connection counts against its connecting site's limit, or is
  closed over it. A site is known while an active share remembers a successful token check for it.
  Each share remembers only its most recently checked peers, and forgets them on revocation or
  restart. Unknown sites share one small pool. An evicted or new peer may need to retry if that
  pool is full. Known peers still present a valid share token for every request.
- You see whether your friend has added each share, and its first use, last use and request
  count, never request content.
- A share string and the share entry point carry a version. A mismatch tells the person on the
  older side to update Dotcore.

Sites reach each other for sharing over tailcat: an account-less WireGuard tunnel that connects
directly when the networks allow it and through a relay otherwise, with no port forwarding.

- The tailcat address only makes the share entry point reachable. The share token is the access
  control, so a revoked holder still reaches the entry point and is refused.
- The share entry point listens only on the site's tailcat address, never on a host network
  interface. The site manager node hosts it.
- Tailcat starts only when the site has an active share, or a model added from one, and stops when
  none remain. On the sharing side it stops only after a grace long enough for each receiving
  site's next health check, so revoking the last share reads as revoked, not offline. Nothing
  contacts a relay before sharing is used, and a site's start never waits on tailcat.
- A site's tailcat identity is its own, separate from node identities, and stays the same across
  restarts, so a share string keeps working.
- Public relays are the default. A site may name its own.

## Resources

### Identities and policy

- Users, machine identities, roles, permissions, sessions, API keys, identity provider configuration
  and access policy, all owned by the identity and access manager.
- Console settings are site-wide, and the site manager owns them ([sites](sites.md#site-manager)).
  Per-user preferences, such as how one person's console looks, belong to the identity and access
  manager.

### User

- Has a stable identity apart from its username.
- A protected site has one or more users. The first, its administrator, is created during setup
  ([setting up the administrator](#setting-up-the-administrator)).
- A password is kept only as a slow, salted hash. It has a minimum length and no composition rules.
- An external identity provider, when configured, only proves who someone is. Its identity is
  linked to one user by the provider's own stable identity for that person, never by email address.

### Credentials

Every client credential carries one access level: managing the site, inference only, or one shared
route.

| Credential | Held by | Access | Lifetime |
| --- | --- | --- | --- |
| Session | The console, for a signed-in user | The user's access | Until sign-out, idle expiry, maximum age or a password reset |
| Local credential | `dotc` run by the site folder's owner, on the site manager node's machine | Manages the site | One run of the site manager process |
| API key | A user's scripts and SDKs | Inference only | Until revoked, or its optional expiry |
| App key | One application deployment that uses the site's models | Inference only | While its deployment exists and isn't being torn down |
| Coding agent credential | One coding agent `dotc` starts on the site manager node's machine | Inference only | Until the original agent process exits, even if its children keep running. Survives server restarts while that process is alive |
| Share token | A receiving site | One shared route ([model share](#model-share)) | Until the share is revoked |

- Every credential is an opaque random token, never a signed one, so revoking applies at once and
  there is no signing key to leak.
- For sessions, API keys and share tokens, the site keeps only what verifies them. The local
  credentials and app keys are kept as they are, since their holders read them from the site:
  the local credentials in the access store, and an app's key with its deployment.
- Revoking or expiring a credential applies from its next call and ends its open streams, except for
  a share token, whose rules are in [sharing a model](#sharing-a-model). It doesn't undo what the
  credential already did.
- An API key has a name, an owner, and when it was created and roughly when it was last used.
- An app's key is one of its deployment's secret parameters ([secrets](#secrets)). It is accepted
  while that deployment exists and isn't being torn down, so removing the app, or forcing out its
  node, ends the key with no separate cleanup.

### Secrets

- Ordinary site declarations refer to secrets. They never contain the values, even in memory.
  This includes provider credentials and copies in launch arguments. The site manager keeps the
  values in a separate plaintext file accessible only to the account running Dotcore. This trusts
  the manager's disk and anyone who can read its backups. Sign-in records and machine identities
  stay separate.
- A deployment's secret parameters, such as an app login or an engine key, belong to that
  deployment. Its controller generates or accepts them at creation, keeps them with the
  deployment, and gives each workload only the value or derived form it needs.
- The management API leaves the secrets of a deployment out of what it returns, its provider key
  included, and names which ones are set. Someone who manages the site sees one only by asking for
  it explicitly. A friend's model's share token and address are never shown again. Logs, diagnostics
  and telemetry never carry any of them.
- A credential that can't be asked for later, such as an API key or a share string, is returned
  once, when it's created.
- The management API accepts a Hugging Face token and reports whether one is set. It may show a
  short identifying prefix, never the full token. The manager gives the full token only to the
  artifact manager for an assigned model download, never to the workload. For a worker, check
  the authenticated node, the current manager session and node process, and the deployment
  assignment and generation before releasing the token.
- Verification and serving each receive only the credential capability they need.
- Private provider credentials stay apart from inference client credentials and public connection
  information.
- A site's tailcat identity is kept with its trust state, readable only by the site.

### Model share

- Has an identity, the identity of the one route it grants, the name the receiving site calls it
  by, who it's for, and when it was created, first used and revoked.
- Never changes what it grants. A revoked share never becomes active again.

### Entitlement and usage

- Local entitlement policy and durable usage and request accounting records, owned by the metering
  and entitlement manager.

## Components

### Identity and access manager

#### Responsibilities

- Own identities, roles, permissions, users, sessions, API keys, the local credentials, identity
  provider configuration and access policy.
- Create the administrator during setup, and set a new password on a stopped site, through `dotc`
  on the machine.
- Own model shares, and decide for the share entry point which route a share token allows.
- Supply authentication and authorization decisions to the components that enforce them.

#### Boundaries

- Isn't a traffic proxy. The entry points and the app proxy enforce its decisions.
- Keeps no app key. An app's key lives with its deployment, which the apps controller owns.

#### State

- Users, password hashes, sessions and the local credentials, in its access store
  ([storage](storage.md#access-store)). Authentication policy persists with the site.
- User API keys and model shares, as its records in the site store.

### Cloud connector

#### Responsibilities

- Provide controlled remote-management connectivity between the site and Dotcore's services.

#### Boundaries

- Owns no product state and never overrides local owners.

### Metering and entitlement manager

#### Responsibilities

- Own local entitlement policy and durable usage and request accounting records.

#### Boundaries

- Serving and enforcement consume its decisions without owning policy or accounting state.

## Invariants

- The site's owners keep authority over configuration, workload intent, access policy, readiness and
  locally retained state.
- Healthy local serving and deployed apps continue without Dotcore's services, cloud management or
  the public internet. Acquiring an artifact may need its registry, establishing an external
  identity may need its identity provider, and upstream inference needs its endpoint.
- Upstream locality, trust domain and data egress are explicit.
- Authorization stays local, even when an external identity provider establishes identity.
- Purpose-scoped workload credentials and permitted workload communication grant no platform
  authority. What hosted workloads never get is in [runtime](runtime.md#workloads).
- Holding secrets never transfers product authority or adds a cloud dependency for local serving.
- Local entitlement decisions, durable usage accounting, reconciliation and telemetry continue
  during cloud outages. Synchronization and settlement are separate concerns.

## Future direction

- Single sign-on, machine-local secrets and audit identity.
- Managing a site from another machine, with `dotc` or scripts, through management API keys over
  an encrypted connection. Revoking such a key won't undo what it did, such as approving a machine.
- Changing your password from a signed-in session.
- Team and identity operations, with visibility into team capacity and consumption.
- Customer-approved remote-access boundaries.
- Binding a model share to the first receiving site that uses it.
- Sharing an app with a friend's site, through the app proxy.

## Open decisions

- Secret custody, credential lifecycle and protected diagnostic access.
- Identity provider selection, usage synchronization, billing, settlement and export.
- Cloud connector transport, connectivity policy, disablement and failover.
- Roles allowed to run disruptive operations, and later administration workflows.

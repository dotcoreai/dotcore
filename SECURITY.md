# Security policy

Dotcore is in alpha. Security is best effort for now.

## Supported versions

There is no release yet. Security fixes land on `main` only, until the first release.

## Report a vulnerability

Don't open a public discussion, issue or pull request for a vulnerability.

- Report it privately through GitHub: on the repository's Security tab, choose "Report a vulnerability".
- If you can't use GitHub, email [security@dotcore.ai](mailto:security@dotcore.ai).

Include what you found, how to reproduce it, and the Dotcore revision you tested. We aim to reply within a week, and we'll tell you when a fix lands.

## Known limitations

These are planned work, not vulnerabilities to report:

- **New and reset sites are open by default.** Anyone who can reach an open site can manage it, reveal saved deployment secrets and use its models. A website could also reach it through your browser via DNS rebinding. Use a [restrictive proxy](docs/install.md#reverse-proxy) or [enable authentication](docs/install.md#security) before exposing the site to others.
- **Open routes allow anonymous inference.** On a protected site, keep **Require API key** on unless you trust everyone who can reach the route. This includes access to fallback models, which can incur charges or use a friend's grant.
- **Connections may be unencrypted.** HTTP does not protect passwords, sessions or other traffic from someone on the network. Use a trusted network or provide HTTPS through a trusted proxy.
- **Protect the site folder and its backups.** Dotcore stores configuration secrets in a separate, unencrypted file readable only by the account running Dotcore. Anyone with a copy can use those credentials. Back up and restore the configuration and secrets together while the site is stopped.
- **Open ports.** Console, management and inference addresses may be reachable by others on the network. Sharing a model with a friend opens no inbound port: a site that shares a model or uses a friend's model keeps an outgoing encrypted connection, direct or through public relays. A share reaches only its one model, and you can revoke it at any time.
- **Programs on the same machine can call engines.** Engines answer only on the machine they run on, but ask for no key. Any program running there, whichever user started it, can use the loaded models without signing in. On Linux, containers on Docker's default network and other engines can't reach an engine that runs in Docker.
- **No per-model permissions or Dotcore sign-in for apps.** An inference key can call every route on the site, but cannot manage the site. App pages use the app's own login, if it has one.

Run Dotcore only on a network you trust. [Install and set up](docs/install.md#security) explains which address to choose.

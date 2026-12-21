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

- **Management sign-in only.** Guided setup creates an administrator for the console and site management. The inference endpoint has no authentication: anyone who can reach it can use the site's models. A site explicitly created or reset with `--no-auth` also allows anyone who can reach management to change it; the choice persists across restarts.
- **Connections may be unencrypted.** HTTP does not protect passwords, sessions or other traffic from someone on the network. Use a trusted network or provide HTTPS through a trusted proxy.
- **Open ports.** Console, management and inference addresses may be reachable by others on the network. Sharing a model with a friend opens no inbound port: a site that shares a model or uses a friend's model keeps an outgoing encrypted connection, direct or through public relays. A share reaches only its one model, and you can revoke it at any time.
- **No isolation between users or apps.** Every user and app on a site can reach every model and app on it.

Run Dotcore only on a network you trust. [Install and set up](docs/install.md#security) explains which address to choose.

# Open WebUI agentic instructions

## How it is built

* [`docker-image.lock.json`](docker-image.lock.json) pins the upstream image; nothing is built here.
* Login defaults on except on open development sites. Sign-up is always off. `require-login` drives
  `WEBUI_AUTH`, and only the admin email and password bindings depend on it: with login off they are
  not set at all, because Open WebUI creates the admin from them even with login off and then
  refuses visitors with an "existing users" error.
* With login on, Open WebUI creates the admin only when its data folder has no user, so login needs
  a fresh data folder, which each deployment has. A data folder opened with login off holds a
  default admin that stays valid and skips the parameters' admin. `WEBUI_ADMIN_NAME`,
  `WEBUI_SECRET_KEY` and `DEFAULT_USER_ROLE` stay unbound.
* Persistent configuration is off. The catalog binds the site's inference URL and the
  deployment's inference key to the environment. Data lives at `/app/backend/data`.

## Update

1. `just image-lock ghcr.io/open-webui/open-webui:<version>` (locks linux/amd64 and linux/arm64).
2. Run the checks below, then set `version` in the catalog declaration.

## Validate

1. On a protected Docker apps site, deploy a model and Open WebUI with the defaults.
2. Open the app from the console. Check that it requires sign-in, then use the email and password
   in the deployment sidebar.
3. On an open development site, use a fresh deployment with the defaults. Check that it opens
   straight into chat and the container has no admin email or password variable.
4. In both cases, check that the model list shows the site's routes and one chat returns an answer.

# dotc share

A model share lets a friend's Dotcore site call one of this site's models, an inference route,
under a name fixed when the share is created. A share string a friend sent adds their model here.

## Share a model

1. Pick the route: `dotc share create <route> --with <who>`.
2. It prints the share string once. Hand it to the person who asked for it; nothing can show it
   again. If it is lost, revoke the share and create a new one.
3. Follow its use: `dotc share list`.

## Add a friend's model

1. Pipe the share string a friend sent: `dotc share add --share-string-file /dev/stdin`. It waits
   for their site, checks the share and waits until the model is ready, under a route named after
   the shared name unless `--route` names another. A model that can't become ready, such as
   one whose share was revoked, ends the command with the reason; `--timeout` bounds the wait.
2. `dotc model show <deployment>` shows the model's state on their site and why it isn't ready.

## Rules

- The share string is a bearer secret: anyone holding it can use the model. Never write it to
  files, logs, commits or other tools.
- Only routes whose models all run on the site's own machines can be shared.
- While a route is shared, the site refuses to delete it or add an upstream model to it. Revoke the
  share first: `dotc share revoke <share> --yes`. Revoking is permanent.

# Models

The models you run come from a vetted catalog. Each is measured on real hardware, so Dotcore knows how much memory it takes and what fits on each of your machines before it loads anything. You can also use models served from somewhere else: a provider, or a friend's Dotcore site. Your tools call all of them through the same endpoint.

| You want to                                | Start here                                                |
| ------------------------------------------ | --------------------------------------------------------- |
| Run a model on your machines               | [Deploy a model](#deploy-a-model)                         |
| Choose the name your tools call            | [Routes](#routes)                                         |
| Use a model from a provider or server      | [Upstream models](#upstream-models)                       |
| Share a model, or use a friend's           | [Share models with friends](#share-models-with-friends)   |

## Deploy a model

Open **Models**, then **Catalog**, and pick a model. From a terminal, use `dotc model catalog` and `dotc model deploy`.

Each catalog model comes with the engine settings to run it. Its measurements show which of your machines it runs on and the largest context that fits each one. A model marked as not sized hasn't been measured yet: it still deploys, but Dotcore can't tell you beforehand whether it fits.

The catalog hides older, deprecated models by default and says how many it hides. Remove the **Deprecated: No** filter to show them; a deprecated model carries a **Deprecated** badge and still deploys. In a terminal, `dotc model catalog --all` lists them.

When you deploy, you pick an engine and a memory mode. [Engines](engines.md) helps you choose.

The models you deployed are under **Models**. Open one to see its state, change its settings, or pause it to free its memory. To have that happen on its own, see [Scheduling](scheduling.md).

## Routes

A route is the name your tools ask for. Each model you deploy gets one. Find them under **Routes**, where **Connect** shows how to hook up a tool.

A route can list fallback models: when the first one can't answer, the next one does. [Scheduling](scheduling.md#using-both-and-routes) says what happens when the first one is asleep.

To put several models behind one name, use **Create route**.

## Upstream models

An upstream model runs outside your site, on any service with an OpenAI-compatible API. Add it with **Connect upstream**, in **Models**, then **Catalog**. You need its base URL, its model ID and, if it asks for one, an API key.

It's for chat only. It gets a route like your other models, and can be a fallback for a model you run yourself. Dotcore sends its requests, prompts included, to that service.

## Share models with friends

You can let a friend's Dotcore site use one of your models, and use theirs. The two sites connect through tailcat, an encrypted tunnel that needs no account and no open port. It connects them directly when it can, and through public relays otherwise.

To share a model, use **Share** in the model's menu on the **Models** page, on the model or its route, or `dotc model share create`. You get a message to send your friend privately, copied for you. It holds the share string: anyone holding it can use that one model, and nothing else on your site, until you revoke the share. Their requests wake the model like yours do, so they can pause other models that share its memory. See [Scheduling](scheduling.md).

Your shares are under **Shares**, in **Models**, where you can see their use and revoke them. Revoking is permanent.

To use a friend's model, paste their share string, or the whole message it came in, on any console page outside a text box or in **Add from a friend**, next to **Connect upstream**, or run `dotc model share add`. It gets a route like your other models.

If your friend's model is asleep, your request can wait while it wakes. Keep Dotcore up to date on both sites so the connection stays open during a long wait.

If your friend's site goes offline, Dotcore reconnects automatically. The model may take a minute or two to show as ready again. A new request can trigger an earlier check or use another model, depending on your route's fallback settings.

---

Next: [Engines](engines.md).

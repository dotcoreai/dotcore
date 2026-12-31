# Models

You can run models from the catalog on your machines or connect to models served by a provider or a friend's Dotcore site. Your tools call all of them through the same endpoint.

| You want to                           | Start here                                              |
| ------------------------------------- | ------------------------------------------------------- |
| Run a model on your machines          | [Deploy a model](#deploy-a-model)                       |
| Choose the name your tools call       | [Routes](#routes)                                       |
| Use a model from a provider or server | [Upstream models](#upstream-models)                     |
| Share a model, or use a friend's      | [Share models with friends](#share-models-with-friends) |

## Deploy a model

Open **Models**, then **Catalog**, and pick a model. From a terminal, use `dotc model catalog` and `dotc model deploy`.

A sized profile shows what fits on each machine and the largest context you can use. You can still deploy a **Not sized** profile, but Dotcore can't estimate what fits. Use **Full GPU** to let the engine size itself to free memory.

Deprecated models still deploy. To include them, remove the **Deprecated: No** filter or run `dotc model catalog --all`.

See [Engines](engines.md) for help choosing an engine and memory mode.

Under **Models**, open a deployment to check its state, change settings or pause it to free memory. To pause models automatically, see [Scheduling](scheduling.md).

### Hugging Face downloads

In **Settings**, add a [Hugging Face access token](https://huggingface.co/settings/tokens) for the site. Use a dedicated fine-grained token with read access to the models you need. For a gated model, get access on the model's Hugging Face page first.

Each machine uses the new token for the next file it downloads. Files already downloading continue as before. Removing the site token restores each machine's local Hugging Face login or anonymous access. To revoke a token, do that on Hugging Face, especially if you no longer trust a machine that used it.

## Routes

A route is the name your tools ask for. Each model you deploy gets one. Find them under **Routes**, where **Connect** shows how to hook up a tool.

On a protected site, new routes require an API key by default. You can change **Require API key** when deploying a model or editing a route. An open route lets anyone who can reach the site use every model it can select, including fallbacks. If an upstream charges per request, you pay for those calls.

A route can list fallback models: when the first one can't answer, the next one does. [Scheduling](scheduling.md#using-both-and-routes) says what happens when the first one is asleep.

To put several models behind one name, use **Create route**.

## Upstream models

An upstream model runs outside your site, on any service with an OpenAI-compatible API. Add it with **Connect upstream**, in **Models**, then **Catalog**. You need its base URL, its model ID and, if it asks for one, an API key.

It's for chat only. It gets a route like your other models, and can be a fallback for a model you run yourself. Dotcore sends its requests, prompts included, to that service.

## Share models with friends

You can let a friend's Dotcore site use one of your models, and use theirs. The two sites connect through tailcat, an encrypted tunnel that needs no account and no open port. It connects them directly when it can, and through public relays otherwise.

To share a model, use **Share** in the model's menu on the **Models** page, on the model or its route, or `dotc model share create`. The console copies a message with an install command. Send it privately: anyone with the share string can use that one model, and nothing else on your site, until you revoke the share. Their requests wake the model like yours do, so they can pause other models that share its memory. See [Scheduling](scheduling.md).

Your shares are under **Shares**, in **Models**, where you can see their use and revoke them. Revoking is permanent.

### Use a friend's model

New to Dotcore? Run the install command in your friend's message. It installs Dotcore and adds the model. If you already use Dotcore, you can paste the whole message or the share string on any console page outside a text box or in **Add from a friend**, next to **Connect upstream**, or run `dotc model share add`.

Before adding a friend's model to an open site or route, confirm that everyone who can reach your site may use it. For an unattended add, see `dotc model share add --help`.

Your friend's model gets a route like your other models. If another model already uses the suggested route name, Dotcore adds a suffix. Adding the same share again shows the existing model instead of adding a second copy.

If your friend's model is asleep, give it time to wake up. If their site goes offline, Dotcore reconnects automatically when it comes back.

---

Next: [Engines](engines.md).

# Models

A model runs on one of your machines, or is served from somewhere else: a provider, or a friend's Dotcore site. Your tools call all of them through the same endpoint.

| You want to                           | Start here                                              |
| ------------------------------------- | ------------------------------------------------------- |
| Run a model on your machines          | [Deploy a model](#deploy-a-model)                       |
| Choose the name your tools call       | [Routes](#routes)                                       |
| Use a model from a provider or server | [Upstream models](#upstream-models)                     |
| Share a model, or use a friend's      | [Share models with friends](#share-models-with-friends) |

## Deploy a model

Open **Models**, then **Catalog**, and pick a model. The catalog shows which of your machines it can run on and how much memory it needs. From a terminal, use `dotc model catalog` and `dotc model deploy`.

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

You can let a friend's Dotcore site use one of your models, and use theirs. Neither of you opens a port or makes an account: the two sites connect through public relays, and the traffic is encrypted.

| You want to               | Console                                                                              | Command                                            |
| ------------------------- | ------------------------------------------------------------------------------------ | -------------------------------------------------- |
| Share a model             | **Share a model** on the **Shares** page, or **Share** on a model or route           | `dotc model share create`                          |
| See or revoke your shares | **Shares**, under **Models**; a model or route also lists its shares                 | `dotc model share list`, `dotc model share revoke` |
| Use a friend's model      | **Add from a friend**, next to **Connect upstream**, in **Models**, then **Catalog** | `dotc model share add <share-string>`              |

### Share a model

- Say who it's for, so you can tell your shares apart.
- The dialog's **Send them the share** step offers an install command for a friend who is new to Dotcore, the share string for the console, and the `dotc` command.
- You get a share string, shown once. Copy it and send it to your friend privately: anyone holding it can use the model until you revoke the share. If you lose it, revoke the share and create a new one.
- A share reaches that one model. Your other models and your console stay out of reach.
- Your friend's requests wake the model like any other request, and can pause other models that share its memory. See [Scheduling](scheduling.md).
- Only models running on your own machines can be shared, not models you connected from elsewhere. While a model is shared, you can't delete its route. Revoke the share first.

A share is **Waiting** until your friend adds it, then **Added**. Open it in **Shares** to see its use or revoke it. Revoking is permanent, and your friend's copy of the model shows as revoked.

### Use a friend's model

Run the command your friend sent, or add the model yourself:

1. Paste the share string in **Add from a friend**. It is checked as soon as you paste it, before anything is added. Name the route your tools use for it, or keep the name your friend picked.
2. Use it like any of your models, from **Chat** or from your tools. See [Use it from your tools](usage.md#use-it-from-your-tools).

Running your friend's command again is safe: a share you already added is reported with its route, not added twice. If your site already has a route with the shared name, the model gets that name with a suffix.

Open the model to see its **Source**: who shared it, whether you're connected, and what it can do, such as its context size and image input. It also shows whether your friend's model is ready, asleep or starting. If the model isn't usable, it says why and what to do, such as asking for a new share string after a revoke.

A request that stays silent for a minute is cut. If your friend's model has to wake up first, the first request can fail; send it again once the model is ready.

Run `dotc model share --help` for the rest.

---

Next: [Engines](engines.md).

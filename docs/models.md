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

Each catalog model comes with the settings to run it on one or more engines. A sized profile shows what fits on each machine and the largest context you can use. A profile marked **Not sized** still deploys, but Dotcore cannot estimate what fits before loading it. Use **Full GPU** to let the engine size itself to free memory.

The catalog hides older, deprecated models by default and says how many it hides. Remove the **Deprecated: No** filter to show them; a deprecated model carries a **Deprecated** badge and still deploys. In a terminal, `dotc model catalog --all` lists them.

When you deploy, you pick an engine and a memory mode. [Engines](engines.md) helps you choose.

For Muse Glimmer 1.5 30B on Blackwell, choose **Meta NVFP4** for the sized vLLM profile. **NVFP4 on Basalt** and **Meta Q4_K on Strata** are not sized. Both let you turn on **Vision** for images or turn off **DFlash 2** to run without the assistant. If your client requires a tool call with no accompanying text, use the vLLM profile. Basalt and Strata can return text alongside the call.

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

To share a model, use **Share** in the model's menu on the **Models** page, on the model or its route, or `dotc model share create`. The console copies a message with an install command. Send it privately: anyone with the share string can use that one model, and nothing else on your site, until you revoke the share. Their requests wake the model like yours do, so they can pause other models that share its memory. See [Scheduling](scheduling.md).

Your shares are under **Shares**, in **Models**, where you can see their use and revoke them. Revoking is permanent.

### Use a friend's model

New to Dotcore? Run the install command in your friend's message. It installs Dotcore and adds the model. If you already use Dotcore, you can paste the whole message or the share string on any console page outside a text box or in **Add from a friend**, next to **Connect upstream**, or run `dotc model share add`.

Your friend's model gets a route like your other models. If another model already uses the suggested route name, Dotcore adds a suffix. Adding the same share again shows the existing model instead of adding a second copy.

If your friend's model is asleep, give it time to wake up. If their site goes offline, Dotcore reconnects automatically when it comes back.

---

Next: [Engines](engines.md).

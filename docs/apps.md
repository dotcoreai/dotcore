# Apps

Deploy an app from **Apps**, then **Catalog**, or with `dotc app deploy`. Open it from the console.

| App                      | What it's for                                 | Login                             |
| ------------------------ | --------------------------------------------- | --------------------------------- |
| [Open WebUI](#open-webui) | Chat with your models                         | On by default; set at deployment  |
| [ComfyUI](#comfyui)       | Generate images and video from workflows      | None                              |
| [Hermes](#hermes)         | An AI agent with tools, memory and a dashboard | Required                          |
| [n8n](#n8n)               | Automate workflows that call your models      | Required                          |

## Open WebUI

Upstream: [Open WebUI](https://github.com/open-webui/open-webui).

**Using it**

- Open the app from the console and sign in with the email and password in the deployment's sidebar.
- If **Require login** is off, you go straight to chat. Login is on by default except on development sites with site authentication disabled.
- In chat, your routes appear as models.

**Good to know**

- Sign-up is closed: only the admin account exists.
- If you change the admin password inside Open WebUI, the sidebar still shows the first one.
- Dotcore re-applies its settings at each start, so editing those in the app doesn't last.

## ComfyUI

Upstream: [ComfyUI](https://github.com/Comfy-Org/ComfyUI).

**Using it**

- When a workflow needs a model you don't have, the editor offers to download it. Public models from Hugging Face and Civitai work; for ones that need a login, download them yourself and put them in the models storage.

**Good to know**

- No login, and custom nodes can run any code: use it on a trusted network only.
- Downloaded models are shared by every ComfyUI deployment on the machine and survive removing a deployment. To keep them with one deployment instead, pick **This deployment** for models under **Advanced**.
- Custom nodes, inputs and outputs belong to the deployment and go away with it.
- It runs on an NVIDIA GPU when there is one, otherwise on the CPU (as on a Mac). Keep the VRAM mode setting on `auto`.
- Custom nodes that need extra Python packages aren't supported.
- Dotcore doesn't estimate its memory: it depends on each workflow.

## Hermes

Upstream: [Hermes Agent](https://github.com/NousResearch/hermes-agent).

**Using it**

- Sign in to the dashboard with the username and password in the deployment's sidebar.
- Link a route when you deploy to give it a default model; otherwise pick one in the dashboard before chatting.
- Use the coding recommendations. If you pick another model, give it at least 64,000 tokens of context per request. With less, Hermes can report that even a new chat is too long.

**Good to know**

- The agent has full tool and terminal access inside its container.
- Pausing and resuming keeps you signed in. Renaming the linked route or redeploying the app signs you out and clears sessions, memory and settings.

## n8n

Upstream: [n8n](https://github.com/n8n-io/n8n).

**Using it**

- Sign in with the email and password in the deployment's sidebar.
- Use the ready-made **Dotcore Inference** credential in n8n's OpenAI nodes.
- In the OpenAI node's **Message a model**, turn off **Store**: Dotcore doesn't store responses, so the request fails with it on.

**Good to know**

- Webhooks have no login: their path is the only guard.
- Webhook URLs use the machine's address at deploy time. If it changes, deploy the app again.
- Telemetry, version notifications and the AI Assistant are off.

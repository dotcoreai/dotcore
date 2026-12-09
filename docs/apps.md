# Apps

Apps run next to your models and use them. Each one runs in Docker, on Linux and on macOS. Find them under **Apps**, then **Catalog**, or deploy one from a terminal with `dotc app deploy`.

| App                       | What it's for                                  | Login                         |
| ------------------------- | ---------------------------------------------- | ----------------------------- |
| [Open WebUI](#open-webui) | Chat with your models                          | Optional, set when you deploy |
| [ComfyUI](#comfyui)       | Generate images and video from workflows       | None                          |
| [Hermes](#hermes)         | An AI agent with tools, memory and a dashboard | Set when you deploy           |
| [n8n](#n8n)               | Automate workflows that call your models       | Set when you deploy           |

## Open WebUI

[Open WebUI](https://github.com/open-webui/open-webui), a chat interface for your models.

- Open it from the console. Login is off by default, so it opens straight into the chat. It lists the site's inference routes as models.
- To require login, turn on "Require login" when you deploy, then sign in with the email and password in the deployment's sidebar.
- The admin email and password apply only when login is required. Sign-up is closed.
- The password is the admin's initial one. If you change it inside Open WebUI, the sidebar still shows the old one.
- Each start re-applies the settings Dotcore sets, so changes you make to them in the app don't last.
- Chats and settings live in the deployment's data.

## ComfyUI

[ComfyUI](https://github.com/Comfy-Org/ComfyUI), a node-based editor for generating images and video.

- Open it from the console.
- When a workflow needs a model you don't have, the editor offers to download it onto the server. Public models from Hugging Face and Civitai work. Models that need a login don't; download them yourself and place them in the models storage.
- By default, downloaded models live in storage shared by every ComfyUI deployment on the node. They survive restarts and removing a deployment, and stay until the site is reset or an operator removes them. Choosing "This deployment" for models in Advanced keeps them with the deployment and deletes them at teardown.
- Custom nodes, inputs, outputs and user state live in the deployment's own storage. Removing the deployment deletes them.
- It has no login, and custom nodes can run any code. Use it on a trusted network only.
- With shared models, one deployment on a node can place a model file that another loads, including formats that run code when loaded. Each already runs as root without a login, so this grants no new authority.
- It uses an NVIDIA GPU when the machine has one (driver 580 or newer), and the CPU otherwise, as on a Mac.
- Keep the VRAM mode setting on `auto`. The other modes need an NVIDIA GPU.
- Custom nodes that need extra Python packages aren't supported.
- Dotcore doesn't estimate its memory use, since it depends on each workflow.

## Hermes

[Hermes Agent](https://github.com/NousResearch/hermes-agent), an AI agent with tools, memory and a web dashboard.

- Open the dashboard from the console. Its address stays the same for the deployment's life.
- Log in with the username and password in the deployment's sidebar. The password is generated at deploy unless you type one.
- Chat with the agent on the dashboard's Chat page.
- Link an inference route to make it the default model. Without one, pick a route in the dashboard before chatting.
- The chat runs the agent with full tool and terminal access inside its container.
- Restarting the app logs you out.
- The Hermes agent API is off.
- Hermes keeps its data (sessions, memory, settings) inside the app. It is lost when the app is redeployed or recreated.

## n8n

[n8n](https://github.com/n8n-io/n8n), workflow automation that can call your models.

- Open it from the console and sign in with the email and password in the deployment's sidebar. Set them when you deploy, or leave the password empty to get a generated one.
- A ready-made `Dotcore Inference` credential connects n8n's OpenAI nodes to your models.
- In the OpenAI node's "Message a model", turn off the "Store" option. Dotcore doesn't store responses, so the request fails with it on.
- Webhooks use the app's address and have no login. Their path is the only guard.
- Webhook URLs use the machine's address from when the app was deployed. If that address changes, deploy the app again.
- Workflows, credentials and settings live in the deployment's data. Losing it loses them.
- Telemetry, version notifications and the AI Assistant are off.

# Apps

The apps Dotcore can run next to your models. This folder holds the Docker image of each one.

**Using an app?** The [apps guide](../docs/apps.md) says what each one is for and how to use it.

| App        | Folder                       | In the guide                            |
| ---------- | ---------------------------- | --------------------------------------- |
| Open WebUI | [`open-webui/`](open-webui/) | [Open WebUI](../docs/apps.md#open-webui) |
| ComfyUI    | [`comfyui/`](comfyui/)       | [ComfyUI](../docs/apps.md#comfyui)       |
| Hermes     | [`hermes/`](hermes/)         | [Hermes](../docs/apps.md#hermes)         |
| n8n        | [`n8n/`](n8n/)               | [n8n](../docs/apps.md#n8n)               |

**Working on an app?** Each folder's `AGENTS.md` has its update and test steps, and
[`AGENTS.md`](AGENTS.md) here covers every app and engine image. Apps are declared in
[`catalog/applications/`](../catalog/applications).

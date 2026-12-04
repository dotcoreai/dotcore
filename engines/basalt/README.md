# Basalt engine

[Basalt](https://github.com/jesdga95/basalt), for Qwen4 and other models packed for it, on NVIDIA
Blackwell GPUs.

## Good to know

* Blackwell GPUs only: RTX 50 series and RTX PRO 6000 on x86_64 Linux, GB10 on arm64 Linux.
* NVIDIA driver 580 or newer. Driver 615 before 615.71.09 makes replies loop; use a different
  version.
* Models come as packs, and Basalt reads the pack's n-gram table from disk as it runs. Keep model
  files on a fast local disk.

Maintaining it: [`AGENTS.md`](AGENTS.md).

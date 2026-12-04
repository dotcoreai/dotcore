# One vLLM release's image: upstream's image, pinned by digest in the release's pin folder.
release:
{ }:

{
  registry.lock = release + "/docker-image.lock.json";
}

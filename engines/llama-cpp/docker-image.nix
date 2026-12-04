# One llama.cpp release's CUDA server image: upstream's image, pinned by digest in the release's pin
# folder.
release:
{ }:

{
  registry.lock = release + "/docker-image.lock.json";
}

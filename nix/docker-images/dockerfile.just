# Recipes of a Dockerfile Docker image folder: the shared image recipes plus the store build.

import 'image.just'
import 'dockerfile-store.just'

# Add this host's local build of the image to the Nix store, kept from garbage collection until `just dev::clean` or the checkout's removal, and merge its record for this host's platform into docker-image.stored.json.
[group('image')]
image-store: (_image-store (module_directory() / "docker-image.stored.json") image_package)

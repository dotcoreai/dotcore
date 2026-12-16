# Recipes of an engine folder whose releases each build a Dockerfile Docker image: the shared release
# recipes plus the store build.

import 'releases.just'
import 'dockerfile-store.just'

# Add this host's local build of release <key>'s image to the Nix store, kept from garbage collection until `just dev::clean` or the checkout's removal, and merge its record for this host's platform into the release's docker-image.stored.json.
[group('image')]
image-store key: (_image-store (module_directory() / "releases" / key / "docker-image.stored.json") ("engines." + engine + "-" + key + ".docker"))

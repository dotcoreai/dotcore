# Recipes of a registry Docker image folder: the shared image recipes plus the lock refresh.

import 'image.just'
import 'registry-lock.just'

# Regenerate docker-image.lock.json from an upstream `repository:tag` or `repository@sha256:…` (default: the lock's own), for the lock's platforms or the given `platform[=tag|sha256:…]` arguments.
[group('image')]
image-lock reference="" *platforms: (_image-lock (module_directory() / "docker-image.lock.json") image_package reference platforms)

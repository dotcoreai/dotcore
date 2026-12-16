# Recipes of an engine folder whose releases each pin an upstream registry Docker image: the shared
# release recipes plus the lock refresh.

import 'releases.just'
import 'registry-lock.just'

# Regenerate release <key>'s docker-image.lock.json, creating its pin folder, from an upstream `repository:tag` or `repository@sha256:…` (default: the lock's own), for the lock's platforms or the given `platform[=tag|sha256:…]` arguments.
[group('image')]
image-lock key reference="" *platforms: (_image-lock (module_directory() / "releases" / key / "docker-image.lock.json") ("engines." + engine + "-" + key + ".docker") reference platforms)

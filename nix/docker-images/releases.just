# Recipes of an engine folder whose releases are pin folders, `releases/<key>/`, each pinning the
# registry Docker image `<engine>-<key>`. Recipes take the release key and run from the repository
# root so the flake resolves.

import 'registry-lock.just'

engine_root := parent_directory(parent_directory(source_directory()))
engine := file_name(module_directory())

# Load release <key>'s image into the current Docker daemon through its Docker image derivation and print the result: reference, image ID and resolution path.
[group('image')]
image-load key:
    cd {{quote(engine_root)}} && nix run .#engines.{{engine}}-{{key}}.docker

# Print release <key>'s recorded image metadata (source, platform, identity) without contacting Docker.
[group('image')]
image-info key:
    cd {{quote(engine_root)}} && nix run .#engines.{{engine}}-{{key}}.docker -- info

# Regenerate release <key>'s docker-image.lock.json, creating its pin folder, from an upstream `repository:tag` or `repository@sha256:…` (default: the lock's own), for the lock's platforms or the given `platform[=tag|sha256:…]` arguments.
[group('image')]
image-lock key reference="" *platforms: (_image-lock (module_directory() / "releases" / key / "docker-image.lock.json") ("engines." + engine + "-" + key + ".docker") reference platforms)

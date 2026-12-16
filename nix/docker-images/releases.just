# Recipes shared by every engine folder whose releases are pin folders, `releases/<key>/`, each
# building as the Docker image `<engine>-<key>`. Recipes take the release key and run from the
# repository root so the flake resolves. `registry-releases.just` and `dockerfile-releases.just` add
# the recipes of each image kind.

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

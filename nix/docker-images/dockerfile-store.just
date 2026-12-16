# Store build shared by Dockerfile Docker image recipes: adds this host's local build of the Docker
# image derivation `package` to the Nix store and merges its record into the `records` file, run
# from the repository root so the flake resolves.

[private]
_image-store records package:
    #!/usr/bin/env sh
    set -eu
    file={{quote(records)}}
    root={{quote(parent_directory(parent_directory(source_directory())))}}
    cd "$root"
    record=$(DOTCORE_DOCKER_IMAGE_ROOTS_DIR="$root/.dotcore/docker-images" nix run .#{{package}} -- store-build)
    { [ -e "$file" ] && cat "$file" || echo '{}'; } | jq --argjson record "$record" '. * $record' >"$file.tmp"
    mv "$file.tmp" "$file"
    echo "recorded $(echo "$record" | jq -r 'keys[0]') in $file"

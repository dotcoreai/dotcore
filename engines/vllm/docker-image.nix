# One vLLM release's image, from its pin folder: upstream's image pinned by digest, or, for a pin
# folder with build pins, that image with one upstream pull request file layered over it by the
# shared overlay Dockerfile. The pin folder holds exactly one of the two pin files.
release:
{ lib }:

let
  lock = release + "/docker-image.lock.json";
  pins = release + "/docker-image.pins.json";
  hasLock = builtins.pathExists lock;
  hasPins = builtins.pathExists pins;
  pinned = lib.importJSON pins;
in
assert lib.assertMsg (hasLock != hasPins)
  "vLLM pin folder ${toString release} must hold exactly one of docker-image.lock.json and docker-image.pins.json";

if hasLock then
  {
    registry.lock = lock;
  }
else
  {
    dockerfile = {
      # Only the Dockerfile and the release's file, so the context's store path, and the recipe
      # hash, is the same on every system.
      context = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./overlay.Dockerfile
          (release + "/${pinned.FILE_NAME}")
        ];
      };
      file = "overlay.Dockerfile";
      # `origin` only records where the file comes from.
      buildArgs = removeAttrs pinned [ "origin" ];
      platforms = [
        "linux/amd64"
        "linux/arm64"
      ];
    };
  }

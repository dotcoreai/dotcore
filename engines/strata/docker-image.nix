# One Strata release's image: the shared Dockerfile and keyless start wrapper, built with the pins of
# the release's pin folder as build arguments.
release:
{ lib }:

{
  dockerfile = {
    # Only the build inputs, so documentation and test edits keep the recipe and its stored images.
    context = lib.fileset.toSource {
      root = ./.;
      fileset = lib.fileset.unions [
        ./Dockerfile
        ./start.py
      ];
    };
    buildArgs = lib.importJSON (release + "/docker-image.pins.json");
    platforms = [
      "linux/amd64"
      "linux/arm64"
    ];
    records = release + "/docker-image.stored.json";
  };
}

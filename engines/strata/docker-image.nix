# One Strata release's image: the shared Dockerfile and keyless start wrapper, built with the pins of
# the release's pin folder as build arguments.
release:
{ lib }:
let
  pins = lib.importJSON (release + "/docker-image.pins.json");
  extraShapeArgs = [
    "NEMOCHONK_URL"
    "NEMOCHONK_CHECKSUM"
    "NEMOCHONK_VERSION"
    "GLIMMER_URL"
    "GLIMMER_CHECKSUM"
    "GLIMMER_VERSION"
  ];
  hasPin = name: builtins.hasAttr name pins;
  hasExtraShapes = lib.any hasPin extraShapeArgs;
  glimmerOnly = (pins.GLIMMER_VERSION or null) == "0.1.93";
  # A source fileset has the same identity on Linux and macOS, which share the arm64 record.
  context = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions (
      if glimmerOnly then
        [
          ./Glimmer.Dockerfile
          ./start_glimmer.py
        ]
      else
        [
          ./Dockerfile
          ./start.py
        ]
    );
  };
in
{
  dockerfile = {
    inherit context;
    file = if glimmerOnly then "Glimmer.Dockerfile" else "Dockerfile";
    buildArgs =
      if glimmerOnly then
        pins
      else
        assert lib.assertMsg (
          !hasExtraShapes || lib.all hasPin extraShapeArgs
        ) "Strata arm64 Nano and Glimmer need a URL, checksum and version each";
        pins // lib.optionalAttrs hasExtraShapes { ARM64_PACKAGES = "extended"; };
    platforms = [
      "linux/amd64"
      "linux/arm64"
    ];
    records = release + "/docker-image.stored.json";
  };
}

# One Basalt release's image: upstream publishes only source, and its own Dockerfile builds the image
# at the commit the release's pin folder names. The only addition is `tini` in the final stage,
# appended to that Dockerfile while fetching, so the context's store path (and the recipe hash) is
# the same on every system. See AGENTS.md.
release:
{ fetchFromGitHub, lib }:

let
  pins = lib.importJSON (release + "/docker-image.pins.json");
in
{
  dockerfile = {
    context = fetchFromGitHub {
      owner = "jesdga95";
      repo = "basalt";
      inherit (pins) rev hash;
      postFetch = ''
        cat >> $out/Dockerfile <<'DOCKERFILE'

        # Added by Dotcore: the init process the deployment's command runs under.
        RUN apt-get update \
            && apt-get install -y --no-install-recommends tini \
            && rm -rf /var/lib/apt/lists/*
        DOCKERFILE
      '';
    };
    # CMake builds sm_121 on arm64 and sm_120 elsewhere, so each platform gets its own build.
    platforms = [
      "linux/amd64"
      "linux/arm64"
    ];
    records = release + "/docker-image.stored.json";
  };
}

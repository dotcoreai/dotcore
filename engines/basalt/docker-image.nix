{ fetchFromGitHub }:

{
  dockerfile = {
    # Upstream publishes only source; its own Dockerfile builds the image. The only addition is
    # `tini` in the final stage, appended to that Dockerfile while fetching, so the context's store
    # path (and the recipe hash) is the same on every system. See AGENTS.md.
    # The pin is the v0.7.2 tag's commit.
    context = fetchFromGitHub {
      owner = "jesdga95";
      repo = "basalt";
      rev = "c696074aa19b348df8efcdf2ce5da31f3a61293e";
      hash = "sha256-V/eF0T9pkKL7BjrtECDC272Cfk1IOq8rpXTIbvak8T0=";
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
    records = ./docker-image.stored.json;
  };
}

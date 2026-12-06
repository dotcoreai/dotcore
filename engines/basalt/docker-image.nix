{ fetchFromGitHub }:

{
  dockerfile = {
    # Upstream publishes only source; its own Dockerfile builds the image. The only addition is
    # `tini` in the final stage, appended to that Dockerfile while fetching, so the context's store
    # path (and the recipe hash) is the same on every system. See AGENTS.md.
    # CHECK(https://github.com/jesdga95/basalt/issues/1322): 0.7.0 released -> pin the v0.7.0 tag
    # The pin is an unreleased `main` commit: it holds Qwen4, which no release has yet.
    context = fetchFromGitHub {
      owner = "jesdga95";
      repo = "basalt";
      rev = "84cc024c754e6a8eef883b20b163de46c1b674e5";
      hash = "sha256-FDJssVllrRg4dL7aUXn5FAL9EAD0UElX/UwfJgXDbpM=";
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

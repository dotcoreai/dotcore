# Build the upstream Dockerfile at the release's source pin and add an init process.
# A release can run Basalt as the owner of its bind-mounted deployment storage.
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
      postFetch = lib.optionalString (pins ? models) ''
        substituteInPlace "$out/Dockerfile" \
          --replace-fail 'ARG BASALT_MODELS=all' ${lib.escapeShellArg "ARG BASALT_MODELS=${pins.models}"} \
          --replace-fail '-j"$(nproc)"' '-j2' \
          --replace-fail 'compileall -q -j 0' 'compileall -q -j 2'
      '' + lib.optionalString (pins.useStorageOwner or false) ''
        printf '\nUSER root\n' >> "$out/Dockerfile"
      '' + ''
        cat >> $out/Dockerfile <<'DOCKERFILE'

        # Added by Dotcore: the init process the deployment's command runs under.
        RUN apt-get update \
            && apt-get install -y --no-install-recommends tini \
            && rm -rf /var/lib/apt/lists/*
        DOCKERFILE
      '' + lib.optionalString (pins.useStorageOwner or false) ''
        cat >> "$out/Dockerfile" <<'DOCKERFILE'

        # Dotcore bind-mounts this directory with the node user's numeric ownership.
        RUN <<'INSTALL_LAUNCHER'
        set -eu
        command -v setpriv
        cat > /usr/local/bin/dotcore-basalt <<'LAUNCHER'
        #!/bin/sh
        set -eu
        owner=$(stat -c '%u:%g' /data)
        exec setpriv --reuid="''${owner%:*}" --regid="''${owner#*:}" --clear-groups \
          --bounding-set=-all --inh-caps=-all --no-new-privs sh -ec '
            if [ ! -w /data ]; then
              printf "%s\n" "Basalt cannot write to its deployment storage at /data" >&2
              exit 1
            fi
            exec tini -- /opt/basalt/bin/basalt "$@"
          ' basalt "$@"
        LAUNCHER
        chmod 0755 /usr/local/bin/dotcore-basalt
        INSTALL_LAUNCHER
        ENTRYPOINT ["dotcore-basalt", "serve", "--config", "/data/basalt_config.json", "--host", "0.0.0.0"]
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

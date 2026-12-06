{
  pkgs,
  craneLib,
  root,
  extraTestSourceRoots ? [ ],
  testEnvironment ? { },
}:

let
  # Workspace-local build outputs must not become backend derivation inputs.
  isBackendSourcePath =
    path: pkgs.lib.baseNameOf path != ".direnv" && pkgs.lib.baseNameOf path != "target";

  # Non-Rust files the backend embeds into its binaries at compile time: the CLI's coding-agent
  # provider, its agent skill guides and the hardware simulated inference offers.
  isEmbeddedSource =
    path:
    toString path == toString (root + "/backend/cli/src/code/dotcore-provider.ts")
    || (
      pkgs.lib.hasPrefix (toString (root + "/backend/cli/src/skill") + "/") (toString path)
      && pkgs.lib.hasSuffix ".md" (toString path)
    )
    || pkgs.lib.hasPrefix (toString (root + "/backend/node_hardware/simulated")) (toString path);

  # The protocol crate reaches the repository's contract tree through this link, so a packaged crate
  # carries the contracts.
  isProtoLink = path: toString path == toString (root + "/backend/proto/dotcore");

  # The production source contains only Cargo inputs, protocol definitions, and embedded files.
  backendSrc = pkgs.lib.cleanSourceWith {
    src = root;
    filter =
      path: type:
      isBackendSourcePath path
      && (
        craneLib.filterCargoSources path type
        || pkgs.lib.hasSuffix ".proto" path
        || isProtoLink path
        || isEmbeddedSource path
      );
  };

  # Workspace tests additionally consume protocol trees, fixtures, the gated tests' machine
  # descriptions, and catalog declarations.
  # Local site state and result symlinks must not affect the test derivation.
  backendTestSrc = pkgs.lib.cleanSourceWith {
    src = root;
    filter =
      path: type:
      let
        pathString = toString path;
        containsAdditionalTestSource =
          source: pathString == toString source || pkgs.lib.hasPrefix "${toString source}/" pathString;
      in
      isBackendSourcePath path
      && pkgs.lib.baseNameOf path != ".dotcore"
      && pkgs.lib.baseNameOf path != "result"
      && (
        craneLib.filterCargoSources path type
        || isEmbeddedSource path
        || isProtoLink path
        || pkgs.lib.hasPrefix (toString (root + "/proto")) pathString
        || pkgs.lib.hasPrefix (toString (root + "/backend/fixtures")) pathString
        || pkgs.lib.hasPrefix (toString (root + "/backend/core/tests/gated/machines")) pathString
        || pkgs.lib.hasPrefix (toString (root + "/catalog")) pathString
        || pathString == toString (root + "/backend/.config/nextest.toml")
        || pkgs.lib.any containsAdditionalTestSource extraTestSourceRoots
      );
  };

  backendArgs = {
    pname = "dotcore-backend";
    version = "0.1.0";
    src = backendSrc;
    cargoToml = root + "/backend/Cargo.toml";
    cargoLock = root + "/backend/Cargo.lock";
    sourceRoot = "source/backend";
    cargoExtraArgs = "--locked --package dotc --bin dotc --package dotcore-launcher --bin dotcore-launcher";
    strictDeps = true;
    nativeBuildInputs = with pkgs; [
      clang
      cmake
      protobuf
    ];
    PROTOC = "${pkgs.protobuf}/bin/protoc";
    PROTOC_INCLUDE = "${pkgs.protobuf}/include";
  };

  cargoArtifacts = craneLib.buildDepsOnly backendArgs;

  backendTestArgs = backendArgs // {
    src = backendTestSrc;
    CARGO_PROFILE = "";
    cargoExtraArgs = "--locked --workspace";
  };

  # Cargo's production and test profiles require separate reusable dependency artifacts.
  backendTestArtifacts = craneLib.buildDepsOnly backendTestArgs;

  caBundlePath = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";

  backendTest = craneLib.cargoNextest (
    backendTestArgs
    // {
      cargoArtifacts = backendTestArtifacts;

      postCheck = ''
        # Run doctests separately since nextest doesn't support them yet
        # https://github.com/nextest-rs/nextest/issues/16
        cargo test --locked --workspace --doc
      '';

      # This leaf check emits no archive: crane's target archive is a mtime-selected
      # delta that differs between identical builds, breaking --rebuild determinism.
      doInstallCargoArtifacts = false;

      # Cargo test binaries run in the certificate-less sandbox, so set this unconditionally
      # while eager reqwest native-root clients are constructed.
      SSL_CERT_FILE = caBundlePath;
      RUST_LIB_BACKTRACE = "1";
    }
    // testEnvironment
  );

  backend = craneLib.buildPackage (
    backendArgs
    // {
      inherit cargoArtifacts;

      nativeBuildInputs = backendArgs.nativeBuildInputs ++ [
        pkgs.installShellFiles
        pkgs.makeWrapper
      ];

      # Each shell's completion script only calls back `dotc` on the search path, so it is
      # generated once here from the built binary.
      postInstall = ''
        installShellCompletion --cmd dotc \
          --bash <(COMPLETE=bash $out/bin/dotc) \
          --zsh <(COMPLETE=zsh $out/bin/dotc) \
          --fish <(COMPLETE=fish $out/bin/dotc)
      '';

      # The installed dotc process gets a default only, so callers can override it.
      postFixup = ''
        wrapProgram $out/bin/dotc \
          --set-default SSL_CERT_FILE "${caBundlePath}"
      '';

      meta = {
        mainProgram = "dotc";
        license = pkgs.lib.licenses.asl20;
      };

      passthru.tests.default = backendTest;

      # Integration tests require fixture and runtime inputs outside the package source.
      doCheck = false;
    }
  );

  dotcDevelopmentCommand = pkgs.writeShellApplication {
    name = "dotc";
    runtimeInputs = [ pkgs.nix ];
    text = ''
      exec nix run .#dotc -- "$@"
    '';
  };

  dotcoreDevelopmentCommand = pkgs.writeShellApplication {
    name = "dotcore";
    runtimeInputs = [ pkgs.nix ];
    text = ''
      exec nix run .#dotcore -- "$@"
    '';
  };

  # Fish autoloads a command's completions from `<dir>/fish/vendor_completions.d/<cmd>.fish`
  # under every XDG_DATA_DIRS entry, and the dev shell exposes each package's share dir there.
  # This file generates dotc's completions from the dev shell's dotc itself, on the first
  # completion request, so entering the shell never waits for the dotc build.
  dotcDevCompletions = pkgs.runCommand "dotc-dev-completions" { } ''
    mkdir -p $out/share/fish/vendor_completions.d
    cat > $out/share/fish/vendor_completions.d/dotc.fish <<'EOF'
    # The dev shell's dotc builds the CLI on first use, so completions generate from it
    # only once fish asks for them.
    COMPLETE=fish dotc | source
    EOF
  '';
in
{
  package = backend;
  test = backendTest;
  cli = dotcDevelopmentCommand;
  dotcoreCli = dotcoreDevelopmentCommand;
  dotcDevCompletions = dotcDevCompletions;
}

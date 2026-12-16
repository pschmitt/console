{
  lib,
  stdenv,
  # crane's library for this nixpkgs (`crane.mkLib pkgs`).
  craneLib,
  installShellFiles,
  makeWrapper,
  openssh,
  ipmitool,
  # The jar the scrcpy consoles push to the device; its version has to match.
  scrcpy,
  # openh264 builds Cisco's decoder from source: a C++ compiler and nasm.
  nasm,
}:
let
  cargoToml = lib.importTOML ../Cargo.toml;
  inherit (cargoToml.workspace.package) version;
  # Only what the binary is built from, so editing docs, Nix files or CI does
  # not rebuild it.
  src = lib.fileset.toSource {
    root = ./..;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
      # The tests check the example configuration.
      ../examples/config.toml
    ];
  };
  common = {
    pname = "console";
    inherit version src;
    strictDeps = true;
    nativeBuildInputs = [ nasm ];
    cargoExtraArgs = "--locked";
  };
  # The dependencies, built once: source changes reuse them.
  cargoArtifacts = craneLib.buildDepsOnly common;
in
craneLib.buildPackage (
  common
  // {
    inherit cargoArtifacts;
    nativeBuildInputs = [
      installShellFiles
      makeWrapper
      nasm
    ];
    # The unit tests run here, reusing the built dependencies.
    doCheck = true;
    # They make throwaway keys with ssh-keygen.
    nativeCheckInputs = [ openssh ];

    postInstall = ''
      # The OCI consoles run ssh, the IPMI ones ipmitool; the user's own
      # come first.
      # The scrcpy consoles push scrcpy's own server, which only works with
      # the version it belongs to: the wrapper names both (the configuration
      # can still set server_jar and server_version).
      wrapProgram $out/bin/console \
        --set-default CONSOLE_SCRCPY_SERVER ${scrcpy}/share/scrcpy/scrcpy-server \
        --set-default CONSOLE_SCRCPY_VERSION ${scrcpy.version} \
        --suffix PATH : ${
          lib.makeBinPath [
            openssh
            ipmitool
          ]
        }
    ''
    + lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
      for shell in bash zsh fish; do
        $out/bin/console completions $shell > console.$shell
      done
      installShellCompletion --cmd console \
        --bash console.bash \
        --zsh console.zsh \
        --fish console.fish
    '';

    meta = {
      description = "Open remote consoles (VNC, OpenStack, OCI, serial) by name";
      homepage = "https://github.com/pschmitt/console";
      license = lib.licenses.gpl3Only;
      maintainers = [ lib.maintainers.pschmitt ];
      mainProgram = "console";
      platforms = lib.platforms.linux;
    };
  }
)

# System-wide: the package, and /etc/console/config.toml for every user.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.console;
  shared = import ./settings.nix {
    inherit lib pkgs;
    description = "console, with a system-wide configuration";
  };
in
{
  options.programs.console = shared.options;

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    environment.etc."console/config.toml" = lib.mkIf (cfg.settings != { }) {
      source = shared.format.generate "console-config.toml" cfg.settings;
    };
  };
}

# Per user: the package, and ~/.config/console/config.toml.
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
    description = "console, with a per-user configuration";
  };
in
{
  options.programs.console = shared.options;

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];
    xdg.configFile."console/config.toml" = lib.mkIf (cfg.settings != { }) {
      source = shared.format.generate "console-config.toml" cfg.settings;
    };
  };
}

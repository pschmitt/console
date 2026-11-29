# The options both modules share: the package and the configuration file.
{
  lib,
  pkgs,
  description,
}:
let
  format = pkgs.formats.toml { };
in
{
  inherit format;
  options = {
    enable = lib.mkEnableOption description;

    package = lib.mkOption {
      type = lib.types.package;
      description = "The console package.";
    };

    settings = lib.mkOption {
      inherit (format) type;
      default = { };
      example = lib.literalExpression ''
        {
          defaults.keymap = "de";
          consoles.web-1 = {
            type = "openstack";
            cloud = "prod";
          };
          consoles.lab = {
            type = "vnc";
            port = 5901;
            password_file = "/run/secrets/lab-vnc";
          };
        }
      '';
      description = ''
        The configuration, written as TOML. See docs/configuration.md for
        the settings. Never put a password here: the file lands in the Nix
        store; use `password_file` or `password_command`.
      '';
    };
  };
}

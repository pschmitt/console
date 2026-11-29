# Nix

The flake provides:

| Output | |
| --- | --- |
| `packages.<system>.default` | The `console` binary, with shell completions |
| `nixosModules.default` | `programs.console`: the package and `/etc/console/config.toml` |
| `homeManagerModules.default` | `programs.console`: the package and `~/.config/console/config.toml` |
| `overlays.default` | `pkgs.console` |

Systems: `x86_64-linux`, `aarch64-linux`.

## Flake input

```nix
{
  inputs.console = {
    url = "github:pschmitt/console";
    inputs.nixpkgs.follows = "nixpkgs";
  };
}
```

## NixOS

```nix
{
  imports = [ inputs.console.nixosModules.default ];

  programs.console = {
    enable = true;
    settings = {
      defaults.keymap = "de";
      consoles.web-1 = {
        type = "openstack";
        cloud = "prod";
      };
    };
  };
}
```

## Home Manager

```nix
{
  imports = [ inputs.console.homeManagerModules.default ];

  programs.console = {
    enable = true;
    settings.consoles.lab = {
      type = "vnc";
      port = 5901;
      password_command = "rbw get lab-vnc";
    };
  };
}
```

Both modules take the same options:

| Option | | Default |
| --- | --- | --- |
| `enable` | Install the package and write the configuration | `false` |
| `package` | The package | this flake's |
| `settings` | The [configuration](configuration.md), as a Nix attribute set | `{ }` |

With empty `settings`, no file is written. The configuration ends up in
the world-readable Nix store, which is why passwords are only ever given
as `password_file` or `password_command`.

## Building

```sh
nix build github:pschmitt/console
nix flake check
```

The package build runs the unit tests.

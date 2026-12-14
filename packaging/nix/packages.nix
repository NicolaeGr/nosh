{ inputs, ... }:
{
  perSystem =
    { self', pkgs, ... }:
    {
      packages.default = pkgs.callPackage ./package.nix {
        craneLib = inputs.crane.mkLib pkgs;
      };

      devShells.default = pkgs.mkShell {
        inputsFrom = [ self'.packages.default ];

        packages = with pkgs; [
          brightnessctl
          cargo
          clippy
          rust-analyzer
          rustc
          rustfmt
        ];

        LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [
          pkgs.gtk4
          pkgs.gtk4-layer-shell
          pkgs.libpulseaudio
          pkgs.wayland
        ];

        # Every commit bumps the version; see .githooks/pre-commit.
        shellHook = ''
          if [ -z "$(git config --local core.hooksPath 2>/dev/null)" ] && [ -d .githooks ]; then
            git config --local core.hooksPath .githooks
          fi
        '';
      };
    };
}

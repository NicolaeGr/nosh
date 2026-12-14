{
  lib,
  craneLib,
  makeWrapper,
  pkg-config,
  brightnessctl,
  ddcutil,
  gtk4,
  gtk4-layer-shell,
  libpulseaudio,
  pulseaudio,
  wayland,
  wireplumber,
}:

let
  version = (lib.importTOML ../../crates/nosh-ui/Cargo.toml).package.version;

  runtimeDeps = [
    brightnessctl
    ddcutil
    pulseaudio
    wireplumber
  ];

  src = lib.cleanSourceWith {
    src = ../..;
    filter =
      path: type:
      lib.cleanSourceFilter path type
      && !(builtins.elem (baseNameOf path) [
        ".direnv"
        "result"
        "target"
      ]);
  };

  buildFlags = "-p nosh-ui --no-default-features --features stable";
  testFlags = "-p nosh-core";

  commonArgs = {
    pname = "nosh";
    inherit version src;
    strictDeps = true;

    nativeBuildInputs = [
      makeWrapper
      pkg-config
    ];

    buildInputs = [
      gtk4
      gtk4-layer-shell
      libpulseaudio
      wayland
    ];
  };

  depsCargoLock =
    let
      lines = lib.splitString "\n" (builtins.readFile ../../Cargo.lock);
      previous = [ "" ] ++ lib.init lines;
      pin =
        before: line:
        if
          lib.elem before [
            ''name = "nosh-core"''
            ''name = "nosh-ui"''
          ]
        then
          ''version = "0.0.0"''
        else
          line;
    in
    builtins.toFile "Cargo.lock" (lib.concatStringsSep "\n" (lib.zipListsWith pin previous lines));

  cargoArtifacts = craneLib.buildDepsOnly (
    removeAttrs commonArgs [ "src" ]
    // {
      # Every commit bumps nosh's version (see .githooks/pre-commit), so the
      # dependency build sees nosh's own crates at 0.0.0, which keeps it cached
      # across bumps: no version in their manifests, and the lock to match.
      version = "0.0.0";
      dummySrc = craneLib.mkDummySrc {
        # The real lock would be copied in too, then replaced by `cargoLock`.
        src = lib.cleanSourceWith {
          inherit src;
          filter = path: _: baseNameOf path != "Cargo.lock";
        };
        cleanCargoTomlFilter =
          path: path != [ "package" "version" ] && craneLib.filters.cargoTomlDefault path;
        cargoLock = depsCargoLock;
      };
      buildPhaseCargoCommand = "cargoWithProfile build --locked ${buildFlags}";
      checkPhaseCargoCommand = "cargoWithProfile test --locked ${testFlags} --no-run";
    }
  );
in
craneLib.buildPackage (
  commonArgs
  // {
    inherit cargoArtifacts;

    cargoBuildExtraArgs = buildFlags;
    cargoTestExtraArgs = testFlags;

    postFixup = ''
      wrapProgram $out/bin/nosh \
        --prefix PATH : ${lib.makeBinPath runtimeDeps}
    '';

    meta = {
      description = "A Wayland desktop shell";
      homepage = "https://github.com/nicolaegr/nosh";
      license = lib.licenses.mit;
      mainProgram = "nosh";
      platforms = lib.platforms.linux;
    };
  }
)

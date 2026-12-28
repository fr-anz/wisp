{
  description = "Wisp Wayland desktop agent";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      lib = nixpkgs.lib;
      systems = [ "x86_64-linux" "aarch64-linux" ];
    in {
      packages = lib.genAttrs systems (system:
        let pkgs = nixpkgs.legacyPackages.${system};
        in {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "wisp";
            version = (builtins.fromTOML (builtins.readFile ./crates/wisp/Cargo.toml)).package.version;
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [ "-p" "wisp" ];
            cargoTestFlags = [ "-p" "wisp" ];
            postInstall = ''
              install -Dm644 assets/wisp.desktop -t "$out/share/applications"
              install -Dm644 assets/wisp.svg -t "$out/share/icons/hicolor/scalable/apps"
              install -Dm644 assets/wisp-symbolic.svg -t "$out/share/icons/hicolor/symbolic/apps"
              install -Dm644 LICENSE-MIT LICENSE-APACHE -t "$out/share/licenses/wisp"
            '';
            meta = {
              mainProgram = "wisp";
              platforms = systems;
              license = with lib.licenses; [ mit asl20 ];
            };
          };
        });

      homeManagerModules.default = { config, lib, pkgs, ... }:
        let
          cfg = config.services.wisp;
          service = role: {
            Unit = {
              Description = "Wisp ${role}";
              PartOf = [ "graphical-session.target" ];
              After = [ "graphical-session.target" ];
            };
            Service = {
              ExecStart = "${cfg.package}/bin/wisp ${role}";
              Restart = "on-failure";
              UMask = "0077";
            };
            Install.WantedBy = [ "graphical-session.target" ];
          };
        in {
          options.services.wisp = {
            enable = lib.mkEnableOption "Wisp desktop control";
            enableHud = lib.mkEnableOption "the Wisp HUD";
            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
              description = "Wisp package to run";
            };
          };
          config = lib.mkIf cfg.enable {
            home.packages = [ cfg.package ];
            systemd.user.services.wispd = service "daemon";
            systemd.user.services.wisp-hud = lib.mkIf cfg.enableHud (service "hud");
          };
        };
    };
}

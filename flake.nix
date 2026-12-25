{
  description = "A modern, fast, low-memory Java Language Server in Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];

      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (import nixpkgs { inherit system; })
        );

      mkJavaAnalyzer =
        pkgs:
        pkgs.rustPlatform.buildRustPackage {
          pname = "java-analyzer";
          version = "0.1.0";

          src = pkgs.lib.cleanSource self;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          cargoBuildFlags = [
            "-p"
            "ja-lsp"
          ];

          # Tests rely on a local JDK (jmods/javac) outside the Nix build sandbox.
          doCheck = false;

          meta = with pkgs.lib; {
            description = "A blazing-fast, low-memory, native Rust Java Language Server";
            homepage = "https://github.com/SLin0218/java-analyzer";
            license = licenses.mit;
            mainProgram = "java-analyzer";
            platforms = platforms.unix;
          };
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          pkg = mkJavaAnalyzer pkgs;
        in
        {
          default = pkg;
          java-analyzer = pkg;
        }
      );

      overlays.default = final: prev: {
        java-analyzer = mkJavaAnalyzer prev;
      };
    };
}

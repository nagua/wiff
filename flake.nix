{
  description = "wiff development shell";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    # Pinned to the nixpkgs commit that packaged jj 0.44.0, the version CI
    # installs (.github/workflows/ci.yml). The jj backend tests compare against
    # jj's exact diff output, which changes between releases, so bump this pin
    # together with CI and the test expectations.
    nixpkgs-jj.url = "github:NixOS/nixpkgs/a5c43f1df1e17386c951571ec4a7942d2e9cda2e";
  };

  outputs =
    { nixpkgs, nixpkgs-jj, ... }:
    let
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-darwin"
        "x86_64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);
    in
    {
      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          pkgsJj = nixpkgs-jj.legacyPackages.${system};
        in
        {
          # The Rust toolchain comes from rustup, which reads
          # rust-toolchain.toml; the shell adds the tools the build and test
          # targets expect beyond it.
          default = pkgs.mkShell {
            packages = [
              pkgs.cargo-nextest
              pkgsJj.jujutsu
            ];
          };
        }
      );
    };
}

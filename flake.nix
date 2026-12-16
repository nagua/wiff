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

          # A newer OpenCode for trying `wiff mcp`: `opencode-test` runs it
          # with a private server (not the shared background service, which may
          # be an older version), the `mcp_skills` flag on so MCP servers can
          # offer skills, and its own data, state and cache directories so the
          # newer version never migrates the everyday session database. Config
          # (~/.config/opencode and project opencode.json) is shared. The first
          # run needs a provider sign-in, since credentials live in the data
          # directory.
          opencode = pkgs.mkShell {
            packages = [
              pkgs.opencode
              (pkgs.writeShellScriptBin "opencode-test" ''
                root="''${XDG_STATE_HOME:-$HOME/.local/state}/wiff-opencode-test"
                # The MCP servers OpenCode starts inherit its environment, and
                # wiff finds its sessions through XDG_DATA_HOME too, so pin
                # wiff to the real data directory before moving OpenCode's.
                export WIFF_DATA_DIR="''${WIFF_DATA_DIR:-''${XDG_DATA_HOME:-$HOME/.local/share}/wiff}"
                export XDG_DATA_HOME="$root/data"
                export XDG_STATE_HOME="$root/state"
                export XDG_CACHE_HOME="$root/cache"
                export OPENCODE_FLAGS="mcp_skills"
                # Only the TUI runs on a private server. A subcommand would try
                # to start a second background service on the everyday one's
                # port, so point at the TUI's `/mcps` or the plain `opencode`.
                if [ $# -eq 0 ] || [ -d "$1" ] || [ "''${1#-}" != "$1" ]; then
                  exec ${pkgs.opencode}/bin/opencode --standalone "$@"
                fi
                echo "opencode-test only launches the TUI (optionally in a directory)." >&2
                echo "Check MCP servers with /mcps inside it; use plain \`opencode\` for config commands." >&2
                exit 2
              '')
            ];
          };
        }
      );
    };
}

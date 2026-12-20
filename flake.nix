{
  description = "multiboot: boot any ISO from an exFAT partition, as if booted directly (UEFI)";
  nixConfig = {
    extra-substituters = [ "https://gfauredev.cachix.org" ];
    extra-trusted-public-keys = [
      "gfauredev.cachix.org-1:mGOZ5I0bDVatgwLhbuTasIiWpVjgCyMFjfIZEPjmQfM="
    ];
  };
  inputs = {
    nixpkgs.url = "git+https://github.com/NixOS/nixpkgs?ref=nixos-unstable&shallow=1";
    rust-overlay = {
      url = "git+https://github.com/oxalica/rust-overlay?shallow=1";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "git+https://github.com/ipetkov/crane?shallow=1";
  };
  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      crane,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        # Apple silicon (nixpkgs no longer supports Intel macOS).
        "aarch64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );
      perSystem = forAllSystems (pkgs: import ./nix { inherit pkgs crane nixpkgs; });
    in
    {
      packages = nixpkgs.lib.mapAttrs (_: s: s.packages) perSystem;
      checks = nixpkgs.lib.mapAttrs (_: s: s.checks) perSystem;
      legacyPackages = nixpkgs.lib.mapAttrs (_: s: s.legacyPackages) perSystem;
      devShells = nixpkgs.lib.mapAttrs (_: s: { default = s.devShell; }) perSystem;
      apps = nixpkgs.lib.mapAttrs (_: s: s.apps) perSystem;
      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}

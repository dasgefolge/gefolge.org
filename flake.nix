{
    inputs.flake.url = "github:fenhl/flake";
    outputs = attrs: attrs.flake.lib {
        devShells.default = { pkgs, ... }: {
            packages = with pkgs; [
                cargo
                python3
                sqlx-cli
            ];
        };
        packages.default = { pkgs, ... }: pkgs.rustPlatform.buildRustPackage {
            inherit ((pkgs.lib.importTOML ./Cargo.toml).workspace.package) version;
            pname = "gefolge-web";
            src = ./.;
            buildAndTestSubdir = "crate/front";
            buildInputs = with pkgs; [
                openssl
            ];
            buildNoDefaultFeatures = true;
            cargoLock = {
                allowBuiltinFetchGit = true; # provides access to private crates on fenhl.net, and allows omitting cargoLock.outputHashes
                lockFile = ./Cargo.lock;
            };
            nativeBuildInputs = with pkgs; [
                pkg-config
            ];
        };
    };
}

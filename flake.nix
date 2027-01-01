{
  description = "Standalone PsiSDK for Linux";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      release = builtins.fromJSON (builtins.readFile ./release.json);
      units = builtins.fromJSON (builtins.readFile ./native/units.json);
      base = "https://github.com/${release.repository}/releases/download/${release.tag}";
      version = lib.removePrefix "v" release.tag;
      binaries = {
        x86_64-linux = {
          arch = "x86_64";
          hash = "sha256-ls+jIzK3tX9IOCj8f+KSheLiEYZYFhRh8p3BKlaRFC4=";
        };
        aarch64-linux = {
          arch = "arm64";
          hash = "sha256-GpShCSKPZY3POSkeXh0Ki+0yRCB58LkNhHVzMS3fZDI=";
        };
      };
      eachSystem =
        f: lib.genAttrs (builtins.attrNames binaries) (system: f system nixpkgs.legacyPackages.${system});
    in
    {
      packages = eachSystem (
        system: pkgs:
        let
          binary = binaries.${system};
          meta.mainProgram = "psidk";
          psidk-cli = pkgs.stdenvNoCC.mkDerivation {
            pname = "psidk-cli";
            inherit version meta;
            src = pkgs.fetchurl {
              url = "${base}/psidk-linux-${binary.arch}.tar.gz";
              inherit (binary) hash;
            };
            sourceRoot = ".";
            nativeBuildInputs = [ pkgs.autoPatchelfHook ];
            buildInputs = [ pkgs.glibc ];
            dontStrip = true;
            installPhase = ''
              install -Dm755 psidk "$out/bin/psidk"
              install -Dm644 -t "$out/share/doc/psidk" LICENSE NOTICE.md THIRD-PARTY.txt
            '';
          };
          packs = builtins.attrValues release.packs ++ [ units.archive ];
          stagePack =
            pack:
            let
              archive = pkgs.fetchurl {
                url = "${base}/${pack.name}";
                inherit (pack) sha256;
              };
            in
            "cp ${archive} packs/${lib.escapeShellArg pack.name}";
          psisdk =
            pkgs.runCommand "psisdk-${version}"
              {
                inherit meta;
                nativeBuildInputs = [ psidk-cli ];
                dontFixup = true;
              }
              ''
                export HOME="$TMPDIR"
                mkdir packs "$out" "$out/bin" "$out/libexec"
                ${lib.concatMapStringsSep "\n" stagePack packs}
                psidk install --sdk all --dest "$out/libexec/psisdk" --offline packs
                ln -s ../libexec/psisdk/psidk "$out/bin/psidk"
              '';
        in
        {
          inherit psidk-cli psisdk;
          default = psisdk;
        }
      );

      devShells = eachSystem (
        system: pkgs: {
          default = pkgs.mkShellNoCC {
            packages = [
              self.packages.${system}.psisdk
              pkgs.chromium
            ];
            CHROME = lib.getExe pkgs.chromium;
          };
        }
      );

      checks = eachSystem (
        system: pkgs: {
          tickets =
            pkgs.runCommand "psisdk-tickets"
              {
                nativeBuildInputs = [ self.packages.${system}.psisdk ];
              }
              ''
                export HOME="$TMPDIR"
                psidk --version
                psidk new tickets --example tickets --implementation rust
                psidk test tickets --suite tests/chain.json
                touch "$out"
              '';
        }
      );
    };
}

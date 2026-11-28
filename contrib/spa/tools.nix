# The tools the cheer page's release build uses (default.nix), from the
# nixpkgs that Bark's pinned flake.lock uses, the same tarball and narHash as
# ../regtest/strfry.nix (move them together). Two are newer than that
# nixpkgs has, and are built here from crates.io sources pinned by hash, so
# nothing evaluated is newer than the pin:
#
# - dx 0.7.10, to match the dioxus crates in Cargo.lock, built with
#   `no-downloads` (it uses the tools below instead of fetching its own) and
#   `disable-telemetry`, as nixpkgs builds 0.7.9;
# - wasm-bindgen 0.2.129, which dx and wasm-pack both insist matches the
#   wasm-bindgen crate in Cargo.lock.
#
# esbuild, which dx minifies JavaScript with, is nixpkgs' 0.27.2 (dx 0.7.10
# downloads 0.27.3 when allowed to), as nixpkgs' own dx uses.
#
# clang and llvm-ar compile C for wasm32: secp256k1-sys builds libsecp256k1
# from C. stdenv's gcc can't target wasm, and without them the linker leaves
# libsecp256k1's functions as imports from "env", which no browser can
# satisfy. clang is unwrapped: Nix's wrapper adds flags for the build
# machine. Unwrapped, it still finds its own headers (its resource dir is
# its `lib` output).
let
	nixpkgs = builtins.fetchTree {
		type = "tarball";
		url = "https://releases.nixos.org/nixos/26.05/nixos-26.05.8954.a5cc6f2c37bf/nixexprs.tar.xz";
		narHash = "sha256-z3ACU3NTAstjK+JNjW0zmIH2Q0GYo2pgGfJddesv7Xo=";
	};
	pkgs = import nixpkgs {
		system = "x86_64-linux";
		config = {};
		overlays = [];
	};

	wasm-bindgen-cli = pkgs.buildWasmBindgenCli rec {
		src = pkgs.fetchCrate {
			pname = "wasm-bindgen-cli";
			version = "0.2.129";
			hash = "sha256-pcecKQd7E8Opw6bkFoE569epUi7gh5qpQF1e5PJY6V8=";
		};
		cargoDeps = pkgs.rustPlatform.fetchCargoVendor {
			inherit src;
			inherit (src) pname version;
			hash = "sha256-vmUrWVU7kPJJxO5qIVeAkwQyWDELO1Z4Z5gitz2kco8=";
		};
	};

	dioxus-cli = pkgs.rustPlatform.buildRustPackage rec {
		pname = "dioxus-cli";
		version = "0.7.10";
		src = pkgs.fetchCrate {
			inherit pname version;
			hash = "sha256-kPzo5zRSVs46SjiDRKpKxca8kPcWUgqc/LMKQsk0sC8=";
		};
		cargoHash = "sha256-cvBVIkIqBjXFifYNpL2DqZpQcBaX/59Xw0ZJKUvUcIs=";
		buildFeatures = [ "no-downloads" "disable-telemetry" ];
		env.OPENSSL_NO_VENDOR = 1;
		nativeBuildInputs = [ pkgs.pkg-config ];
		buildInputs = [ pkgs.openssl ];
		# Its tests want the network and the Dioxus monorepo.
		doCheck = false;
	};
in {
	inherit pkgs wasm-bindgen-cli dioxus-cli;
	inherit (pkgs) rustc cargo lld wasm-pack binaryen esbuild;
	clang = pkgs.llvmPackages.clang-unwrapped;
	inherit (pkgs.llvmPackages) llvm;
}

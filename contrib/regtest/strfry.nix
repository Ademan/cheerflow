# strfry 1.1.3, for NIP-42 AUTH (added in 1.1.0, fixed through 1.1.2), built
# with the nixpkgs that Bark's pinned flake.lock uses (the same tarball and
# narHash), so nothing here evaluates code published after that pin. Only the
# source is newer, and it is pinned by hash.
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
in pkgs.strfry.overrideAttrs (old: {
	version = "1.1.3";
	src = pkgs.fetchFromGitHub {
		owner = "hoytech";
		repo = "strfry";
		rev = "16c00df04e264f4d68db5e10a48127f015c7824b"; # tag 1.1.3
		hash = "sha256-27+m8snpT1LRRnOvykNxolvDDh1YXXEw1g0XcwXG3S4=";
		fetchSubmodules = true;
	};
})

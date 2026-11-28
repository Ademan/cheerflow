# The cheer page's release build (`cheerflow-spa.md` §3.12): the page built
# from one git commit, once per network, each with its Content Security
# Policy, and SHA256SUMS over the lot. `./build` runs it.
#
# The source is the commit, not the working tree, so the page's commit (on
# its footer) is what was built, and untracked files can't get in. Crates
# come from Cargo.lock, each checked against its checksum there; the tools
# are tools.nix's. Nothing is downloaded during the build.
{ rev }:
let
	tools = import ./tools.nix;
	inherit (tools) pkgs;
	src = builtins.fetchGit {
		url = toString ../..;
		inherit rev;
		allRefs = true;
	};
	# The networks with a hosted page, and regtest's, for local testing.
	networks = [ "bitcoin" "signet" "regtest" ];
in pkgs.stdenv.mkDerivation {
	pname = "cheerflow-spa";
	version = builtins.substring 0 12 rev;
	inherit src;

	cargoDeps = pkgs.rustPlatform.importCargoLock {
		lockFile = src + "/Cargo.lock";
	};

	nativeBuildInputs = [
		pkgs.rustPlatform.cargoSetupHook
		tools.cargo
		tools.rustc
		tools.lld
		tools.dioxus-cli
		tools.wasm-bindgen-cli
		tools.wasm-pack
		tools.binaryen
		tools.esbuild
		tools.clang
		tools.llvm
	];

	# libsecp256k1's C, for the page's wasm (tools.nix).
	env.CC_wasm32_unknown_unknown = "${tools.clang}/bin/clang";
	env.AR_wasm32_unknown_unknown = "${tools.llvm}/bin/llvm-ar";

	buildPhase = ''
		runHook preBuild
		export HOME=$TMPDIR
		# dx: use the tools above, never fetch its own; and no telemetry.
		export NO_DOWNLOADS=1 DX_TELEMETRY_ENABLED=false
		export CHEERFLOW_SOURCE=${rev}
		cd crates/cheerflow-spa
		for network in ${toString networks}; do
			# dx reports some failures only in its log, and exits 0: when
			# esbuild fails, it ships the JavaScript unbundled, missing the
			# files it imports. Any ERROR in its log fails the build.
			log="$TMPDIR/dx-$network.log"
			CHEERFLOW_NETWORK=$network dx build --release --platform web 2>&1 | tee "$log"
			[ "''${PIPESTATUS[0]}" -eq 0 ]
			if grep -E -q '^ *[0-9.]+s +ERROR ' "$log"; then
				echo "dx logged an error building the $network page:" >&2
				grep -E '^ *[0-9.]+s +ERROR ' "$log" >&2
				exit 1
			fi
			mkdir -p "$TMPDIR/pages"
			cp -r ../../target/dx/cheerflow-spa/release/web/public "$TMPDIR/pages/$network"
			# One build's assets mustn't linger into the next.
			rm -rf ../../target/dx/cheerflow-spa/release/web/public
		done
		runHook postBuild
	'';

	# Each page gets its network's CSP, first in <head>, loses dx's script
	# preload, and is checked (./page): the policy there once, no script
	# preload, nothing inline it would block, every asset and import
	# present, and nothing the browser can't load. A page that fails the
	# check fails the build.
	installPhase = ''
		runHook preInstall
		mkdir -p $out
		for network in ${toString networks}; do
			page="$TMPDIR/pages/$network"
			bash ../../contrib/spa/page finish "$page" "$network" csp.txt
			cp -r "$page" "$out/$network"
		done
		(cd $out && find . -type f | LC_ALL=C sort | xargs sha256sum > $TMPDIR/SHA256SUMS)
		mv $TMPDIR/SHA256SUMS $out/
		runHook postInstall
	'';

	dontFixup = true;
}

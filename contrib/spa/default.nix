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
	];

	buildPhase = ''
		runHook preBuild
		export HOME=$TMPDIR
		# dx: use the tools above, never fetch its own; and no telemetry.
		export NO_DOWNLOADS=1 DX_TELEMETRY_ENABLED=false
		export CHEERFLOW_SOURCE=${rev}
		cd crates/cheerflow-spa
		for network in ${toString networks}; do
			CHEERFLOW_NETWORK=$network dx build --release --platform web
			mkdir -p "$TMPDIR/pages"
			cp -r ../../target/dx/cheerflow-spa/release/web/public "$TMPDIR/pages/$network"
			# One build's assets mustn't linger into the next.
			rm -rf ../../target/dx/cheerflow-spa/release/web/public
		done
		runHook postBuild
	'';

	# The CSP goes in each page's <head>, first, as a <meta>: a static host
	# may set no headers. Regtest's page also reaches the stack's relay, over
	# ws: on loopback.
	installPhase = ''
		runHook preInstall
		mkdir -p $out
		for network in ${toString networks}; do
			if [ "$network" = regtest ]; then
				policy=$(sed '/^connect-src /s|$| ws://127.0.0.1:* ws://localhost:*|' csp.txt)
			else
				policy=$(cat csp.txt)
			fi
			policy=$(printf '%s\n' "$policy" | paste -sd ';' | sed 's/;/; /g')
			page="$TMPDIR/pages/$network"
			grep -q '<head>' "$page/index.html"
			sed -i "s|<head>|<head>\n        <meta http-equiv=\"Content-Security-Policy\" content=\"$policy\">|" "$page/index.html"
			cp -r "$page" "$out/$network"
		done
		(cd $out && find . -type f | LC_ALL=C sort | xargs sha256sum > $TMPDIR/SHA256SUMS)
		mv $TMPDIR/SHA256SUMS $out/
		runHook postInstall
	'';

	dontFixup = true;
}

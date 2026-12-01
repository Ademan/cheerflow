# Regtest stack

`regtest` runs a local stack for integration tests:

- bitcoind, with a `miner` wallet;
- Postgres, for the Ark server;
- `ln-server`: Core Lightning with the `hold` and `cln-grpc` plugins, the Ark server's node;
- captaind, the Ark server, with no fees and rounds only when triggered;
- the payer side: `ln-payer`, a CLN node with a 0.5 BTC channel to `ln-server`, and a bark wallet with 5,000,000 sats boarded;
- strfry, a Nostr relay, with NIP-42 AUTH on and otherwise strfry's defaults.

```
contrib/regtest/regtest deps    # once: build the parts
contrib/regtest/regtest up      # start, setting up on first run (about 20 s)
contrib/regtest/regtest smoke   # pay a fresh wallet by Ark and Lightning, refresh it, check the relay
contrib/regtest/regtest down
```

`regtest help` lists the rest. Everything lives in `target/regtest`, and the ports start at 28000 (`REGTEST_PORT_BASE`). `up` writes `target/regtest/env` for tests.

### A Bark 0.9.0 stack

`BARK_VERSION=0.9.0` runs a second stack beside the first, with captaind and bark 0.9.0, its state in `target/regtest-0.9.0` and its ports from 29000. Everything else is the same parts. Bark's own 0.9.0 dev shell moved to Core Lightning 26.06.10, Second's fork of the `hold` plugin and bitcoind 32.1. This stack keeps the pinned flake's versions, since 0.9.0's `hold.proto` is unchanged and the newer flake inputs postdate the Nix advisory.

```
git -C ../bark worktree add --detach ../bark-0.9.0 bark-0.9.0
BARK_VERSION=0.9.0 contrib/regtest/regtest deps
BARK_VERSION=0.9.0 contrib/regtest/regtest up
BARK_VERSION=0.9.0 contrib/regtest/regtest smoke
```

Each stack's `env` names a wrapper (`REGTEST_SCRIPT`) that keeps commands on that stack.

The tests read `target/regtest/env` unless `REGTEST_ENV` names another:

```
REGTEST_ENV=$PWD/target/regtest-0.9.0/env cargo test -p cheerflow-service --test regtest -- --ignored
```

## Testing the cheer page

`cheerflow serve --regtest` runs the service on the stack: its Ark server, bitcoind and relay, with a wallet of its own in `target/regtest/data/cheerflow-serve` (created on first run, removed by `reset`). No signet funds needed. The endpoint's settings (`--relay`, `--currency`, `--min`, `--max`, `--name`) are saved in that wallet's ledger, so later runs need only the flags that change something.

```
contrib/regtest/regtest up
cargo run -p cheerflow-cli -- serve --regtest --accept     # prints the cheer link
cd crates/cheerflow-spa && CHEERFLOW_NETWORK=regtest dx serve
```

Open the cheer link, send a cheer, then pay from the stack's payer, with what the pay screen's copy button gives:

```
contrib/regtest/regtest pay-invoice <bolt11>               # Lightning
contrib/regtest/regtest pay-ark <ark address> "2100 sat"   # Ark; any amount, for a partial payment
```

The page must be built for regtest, or its invoice checks warn about the network. Rates are live, as on signet, so a fiat amount converts at today's price.

## Where the parts come from

| Part | Version | Source |
|---|---|---|
| bitcoind | 31.1 | a local build, `BITCOIN_BIN` (default `../bitcoin/build-v31.1/bin`) |
| Postgres, Core Lightning, `hold`, `cln-grpc` | 17.11, 26.06.6, 0.3.3 | Bark's Nix flake at a pinned commit |
| captaind, bark | 0.8.0, or 0.9.0 | `cargo build --locked` in a checkout of the `bark-0.8.0` or `bark-0.9.0` tag |
| strfry | 1.1.3 | `strfry.nix`: the same nixpkgs as the flake, with the source overridden |

The flake is Bark's repository (`BARK_REPO`, default `../bark`) at commit `626c9b24`, pinned by narHash. That commit and every input in its `flake.lock` were fetched before the Nix and Lix security advisory of 2026-10-13. `deps` evaluates it without updating or writing the lock file, without `--impure`, and without accepting the flake's `nixConfig`, which would add Bark's binary cache. It builds only the derivations behind the dev shell's `POSTGRES_BINS`, `LIGHTNINGD_EXEC` and `LIGHTNINGD_PLUGIN_DIR`, not the whole shell. The `hold` plugin needs the dev shell's `LD_LIBRARY_PATH`, so `deps` writes a wrapper that sets only that for it.

The nixpkgs in that flake has strfry 1.0.4, which has no NIP-42 AUTH; AUTH arrived in 1.1.0 and was fixed through 1.1.2. `strfry.nix` imports the same nixpkgs tarball as the flake's `flake.lock`, by narHash, and swaps in the 1.1.3 source, pinned by commit and hash. Only that source is newer than the pin, and it is built, not evaluated.

strfry's defaults matter to cheerflow: events are limited to 65,536 bytes of JSON, and ephemeral events (such as the 21059 wraps) older than 60 seconds are rejected. The relay's AUTH `serviceUrl` is `ws://127.0.0.1:<port>`; strfry documents it as a `wss://` URL, but AUTH works over plain `ws://` too. strfry asks for AUTH only when a NIP-70 protected event (one with a `["-"]` tag) is published; there is no setting that requires it for reading. `cheerflow-service`'s `relays_authenticate_with_the_service_key` test relies on this.

`deps` checks that `BARK_SRC` (default `../bark-0.8.0`) is at the `bark-0.8.0` commit before building captaind and bark. A worktree works:

```
git -C ../bark remote add gitlab https://gitlab.com/ark-bitcoin/bark.git
git -C ../bark fetch gitlab tag bark-0.8.0 --no-tags
git -C ../bark worktree add --detach ../bark-0.8.0 bark-0.8.0
```

Server settings follow `captaind_default_cfg` in Bark's test harness (`testing/src/context/mod.rs`), with fees set to zero.

# Regtest stack

`regtest` runs a local stack for integration tests:

- bitcoind, with a `miner` wallet;
- Postgres, for the Ark server;
- `ln-server`: Core Lightning with the `hold` and `cln-grpc` plugins, the Ark server's node;
- captaind, the Ark server, with no fees and rounds only when triggered;
- the payer side: `ln-payer`, a CLN node with a 0.5 BTC channel to `ln-server`, and a bark wallet with 5,000,000 sats boarded.

```
contrib/regtest/regtest deps    # once: build the parts
contrib/regtest/regtest up      # start, setting up on first run (about 20 s)
contrib/regtest/regtest smoke   # pay a fresh wallet by Ark and Lightning, then refresh it
contrib/regtest/regtest down
```

`regtest help` lists the rest. Everything lives in `target/regtest`, and the ports start at 28000 (`REGTEST_PORT_BASE`). `up` writes `target/regtest/env` for tests.

## Where the parts come from

| Part | Version | Source |
|---|---|---|
| bitcoind | 31.1 | a local build, `BITCOIN_BIN` (default `../bitcoin/build-v31.1/bin`) |
| Postgres, Core Lightning, `hold`, `cln-grpc` | 17.11, 26.06.6, 0.3.3 | Bark's Nix flake at a pinned commit |
| captaind, bark | 0.8.0 | `cargo build --locked` in a checkout of the `bark-0.8.0` tag |

The flake is Bark's repository (`BARK_REPO`, default `../bark`) at commit `626c9b24`, pinned by narHash. That commit and every input in its `flake.lock` were fetched before the Nix and Lix security advisory of 2026-10-13. `deps` evaluates it without updating or writing the lock file, without `--impure`, and without accepting the flake's `nixConfig`, which would add Bark's binary cache. It builds only the derivations behind the dev shell's `POSTGRES_BINS`, `LIGHTNINGD_EXEC` and `LIGHTNINGD_PLUGIN_DIR`, not the whole shell. The `hold` plugin needs the dev shell's `LD_LIBRARY_PATH`, so `deps` writes a wrapper that sets only that for it.

`deps` checks that `BARK_SRC` (default `../bark-0.8.0`) is at the `bark-0.8.0` commit before building captaind and bark. A worktree works:

```
git -C ../bark remote add gitlab https://gitlab.com/ark-bitcoin/bark.git
git -C ../bark fetch gitlab tag bark-0.8.0 --no-tags
git -C ../bark worktree add --detach ../bark-0.8.0 bark-0.8.0
```

Server settings follow `captaind_default_cfg` in Bark's test harness (`testing/src/context/mod.rs`), with fees set to zero.

# Cheerflow

Cheerflow is a tipping system, similar to zaps, for live broadcast media such as streaming and podcasting, using Ark and the Lightning Network.

A streamer can receive tips instantly without opening a Lightning channel or acquiring inbound liquidity, then secure their funds when the stream ends.

A major motivation for Cheerflow is to demonstrate the value of Ark, and the potential of lArk, in a use case that suits them particularly well.

## How It Works Today

- Viewers open the streamer's cheer page, and pay with Lightning or Ark.
- The streamer runs a desktop app containing their own Ark wallet, which communicates with the cheer page over Nostr.
- Tips arrive as out-of-round (arkoor) VTXOs, whether they were paid with Ark or Lightning.
- When the streamer stops accepting tips, the app refreshes their out-of-round funds into a round, once they exceed a configurable threshold.
  A higher threshold triggers a refresh mid-stream, to limit how much is exposed at once.

Cheerflow is under development, and runs on signet by default.
It does not yet use lArk, which is discussed below as future work.

## Why Ark Suits Live Broadcasts

Receiving over Lightning requires the user to be online, manage channels, and have inbound liquidity.
There are many ways to mitigate these requirements, but few are attractive to casual users who are new or indifferent to Bitcoin.

Ark removes channel management and inbound liquidity from the user's concerns, and only requires them to come online occasionally to refresh their VTXOs before they expire.
It also offers instant payments using arkoor transfers.
The tradeoff is trust: until an arkoor VTXO is refreshed, its recipient trusts the Ark server not to collude with an earlier holder to double-spend it.
For Lightning payments received as arkoor VTXOs, the Ark server is itself the sender, so the recipient simply trusts the server.
Refreshing the VTXO in a round removes this trust, for a fee set by the server.

A live broadcast is a good match for this tradeoff:

- Tips tend to be small, which limits the amount exposed to arkoor trust.
- The streamer is already online for a planned window, so their software can receive payments and refresh when needed.
- The end of the broadcast is a natural time to refresh everything received, in one batch.

After the refresh, the streamer holds in-round VTXOs with a new expiry, and can go offline until it approaches.

## Future Work: lArk

[lArk](https://github.com/instagibbs/boats/blob/master/08-channels.md) places Lightning channels on top of VTXOs.
Lightning's liveness requirements are onerous for casual users in general, but reasonable for the duration of a planned broadcast.
A streamer could therefore use a lArk channel while they are live, and return to ordinary VTXOs afterwards.

This offers two improvements over receiving with arkoor:

- **Less trust.** If the VTXO backing the channel was issued in a round, payments received over the channel are not exposed to arkoor trust.
  A channel backed by an arkoor VTXO inherits that VTXO's trust requirements instead.
- **Fewer VTXOs.** Many small tips accumulate in a single channel balance, rather than as many small VTXOs which may be uneconomical to exit individually.

### Proposed Flow

lArk is not yet deployed, and the approach below also requires an extension to ARK #8 allowing the server to fund channel opens.
The details are not settled, but the author considers this the most promising approach.

1. The streamer begins streaming, and immediately accepts payments using arkoor, as they do today.
2. The streamer requests a lArk channel with inbound liquidity funded by the server. *This is the step requiring an extension.*
3. The server issues the VTXO backing the channel in a round, and the channel becomes usable once the round is sufficiently confirmed.
4. The streamer receives Lightning payments over the channel, without arkoor trust, for as long as their inbound liquidity lasts.
   Payments beyond that can still be received using arkoor.
5. The streamer ends their stream, and closes the channel into ordinary VTXOs (a "downgrade").
6. The streamer refreshes those VTXOs along with any others received by arkoor, and can then go offline.

The streamer never has to wait for the channel to begin receiving.
The server could batch many channel opens into a single round.
If a streamer abandons their channel without exiting on-chain, the server recovers its liquidity through the normal expiry sweep.

### Short Expiry

The server could back these channels with VTXOs that have a shorter expiry than usual, which bounds how long an abandoned channel can tie up its liquidity.
It could also offer discounted channels in a daily batch, for streamers able to plan a day ahead.

There are limits to how short the expiry can be.
It must cover the broadcast, plus enough time for the streamer to exit unilaterally, which is more than a day using the example parameters in ARK #8.
The expiry is also a hard deadline for the streamer.
The server can sweep an expired channel in its entirety, including the streamer's balance, and the VTXOs from a downgrade inherit the channel's expiry.
The streamer's software must therefore reliably close and refresh, or exit, before then.

### Instant Channels with Equivocation Bonds

Waiting for a round could be avoided by assigning VTXOs the server has already allocated, but the user would have to trust the server not to assign the same VTXO twice.
The author [proposes equivocation bonds](https://delvingbitcoin.org/t/improving-the-security-of-lark-oor-channels-with-equivocation-bonds/2816) to discourage this: assigning a VTXO twice produces a proof which can be used to slash a bond posted by the server.
This would allow a streamer to open a channel on demand, with an economic deterrent in place of pure trust.

This is longer-term research.
It requires a soft fork enabling `OP_CHECKSIGFROMSTACK`, along with `OP_CHECKTEMPLATEVERIFY` or `OP_TEMPLATEHASH`, and questions such as how to size the bond remain open.

## License

Cheerflow is licensed under the [MIT License](LICENSE).

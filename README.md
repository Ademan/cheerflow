# Cheerflow

Cheerflow provides a tipping or zap-like system for live broadcast media such as streaming and podcasting using Ark and the Lightning Network.

# Motivation

A major motivation for Cheerflow is to demonstrate the value of Ark and lArk for incoming payments for casual users.

Casual users have so far largely failed to adopt LN software.
The author attributes it to many factors, but its higher liveness requirements are onerous for many casual users.
There are many ways to mitigate these requirements, but few are attractive to casual users who are also new or indifferent to Bitcoin.
Ark, on the other hand greatly reduces liveness requirements for casual users while offering instant, cheap payments via Ark out-of-round (arkoor) payments.
This trades the liveness requirements for higher trust in the Ark server.
The user can then limit their exposure by rapidly refreshing their VTXOs.

Live broadcast media make for an exceptionally strong example use case for a system like Ark with multiple options to trade liveness and trust.
Firstly, tips during broadcasts tend to be smaller, which reduces inbound liquidity difficulties and decreases the total amount exposed to inferior trust assumptions.
A user may be able to fulfill the liveness requirements of the Lightning Network for the duration of their live broadcast.
Then, at the end they may cheaply refresh VTXOs into lower trust and lower liveness requiring ones.

## lArk (Potentially Improved Trust Model)

Moreover, lArk, lightning channels inside VTXOs, can help to improve the tradeoffs further.
A user with a limited receive window, such as a streamer, can maintain a lArk LN channel for the duration of their receive window.
The lArk channel can have similar or less trust in the Ark server compared to arkoor transfers, depending on the provenance of the inbound liquidity, and LN liveness requirements are acceptable during the planned receive window.
At the end of the receive window, the user can close the lArk channel, and cheaply refresh their VTXO into a new VTXO with standard Ark liveness and trust requirements.

The exact details of this are not settled, and may not be fully supported in lArk as it is specified today.
At present, the author considers the following the most promising approach, given the user already owns a VTXO.

1. The user's VTXO is upgraded to a channel
2. Channel balance is swapped to an arkoor VTXO
   At this point the channel is fully ready to receive payments, and has low trust requirements.
3. The user swaps their OOR VTXO into a new round
   At this point the user has two VTXOs with low trust requirements and a functional channel with inbound liquidity.
4. 2 and 3 may be repeated as needed for the life of the channel
5. The user and Ark server collaboratively close the channel
6. The user refreshes the VTXO from the channel close into a new round
   At this point the user has two VTXOs with low trust and liveness requirements

This gives the user an instant lightning channel with inbound liquidity, and if it's built on the user's own in-round VTXO, it has quite low trust requirements.
The drawback is that the same amount as the requested inbound liquidity has arkoor trust requirements, the same as existing lightning to VTXO swaps.
This liquidity VTXO can be refreshed into a round ASAP without disrupting channel function at all.

Users without existing VTXOs will have to fall back to the naive trust model, where inbound lightning payments are at a reduced trust.

## lArk with Equivocation Bonds

The author demonstrated the application of equivocation bonds to lArk channel opens [here](https://delvingbitcoin.org/t/improving-the-security-of-lark-oor-channels-with-equivocation-bonds/2816).
With it, out-of-round VTXOs can be better trusted, and enable reasonably low trust, instant channel opens.
Users beginning a live broadcast can open a channel on-demand on top of VTXOs allocated by the Ark server with reasonable trust requirements.

# Cheerflow

Cheerflow provides a tipping or zap-like system for live broadcast media such as streaming and podcasting using Ark and the Lightning Network.
A major motivation for Cheerflow is to demonstrate the value of Ark and lArk for incoming payments for casual users.

# Why?

Casual users have so far failed to adopt LN software.
The author attributes it to many factors, but its higher liveness requirements are onerous for many casual users.
Ark, on the other hand greatly reduces liveness requirements for casual users, trading that convenience for higher trust in the Ark server.
This can be mitigated by the ability to refresh VTXOs.

Live broadcast media make for an exceptionally ideal use case for a system with multiple options to trade liveness and trust.
A user may be able to fulfill the liveness requirements of the Lightning Network for the duration of their live broadcast.
Then, at the end they may cheaply refresh VTXOs into lower trust and lower liveness requiring ones.

## lArk (Potentially Improved Trust Model)

Moreover, lArk, lightning channels inside VTXOs, can help to improve the tradeoffs further.
A user with a limited receive window, such as a streamer, can have a lArk LN channel for the duration of their receive window.
The lArk channel can have similar or less trust in the Ark server compared to arkoor transfers, depending on the provenance of the inbound liquidity, and LN liveness requirements are acceptable during the planned receive window.
At the end of the receive window, the user can close the lArk channel, and cheaply refresh their VTXO into a new VTXO with standard Ark liveness and trust requirements.

## lArk with Equivocation Bonds

# Winnable lanes — separate execute instances

Goal: run the lanes where this architecture can actually win **as separate,
isolated services with their own dashboard pages**, in live/execute mode — while
the **Aave V3 mainnet keeper stays in `dry_run` as telemetry, untouched**.

Infra upgrade (dedicated low-latency nodes, custom builders) is deferred — these
lanes are chosen because they do **not** require winning a mainnet latency race.

## Isolation model (same box now, dedicated infra later)

The binary (`mempool-scanner`) is config-driven, so each lane is a **role-scoped
instance** of the same binary:

- Own directory (`/opt/mp-<lane>`), own `.env`, own logs — the running
  `/opt/mempoolscanner` + `mempolscan.service` is never modified.
- Own systemd unit (`mp-<lane>.service`).
- Own dashboard tab/route (`/svr`, `/l2`, `/exotic`) served beside the existing
  mainnet page — not merged into it.
- Live/execute per lane; mainnet stays `dry_run`.

## Lane 1 — SVR / OEV back-running  (fastest; no code change to start)

Won by **bundle bidding on MEV-Share**, not mempool latency → infra-neutral.
The SVR back-runner is an independent subsystem from the keeper's tracked-borrower
liquidations, so an SVR-only live instance is **config-only**:

    EXECUTION_MODE="live"        # SVR submission gates on this
    SVR_FEEDS=<aggregator proxies, comma-sep>
    KEEPER_POLL_SECONDS=0        # disables regular keeper liquidations
    TRACKED_BORROWERS=           # empty: no tracked-borrower liquidations

- ⚠ **Live-validation gate (from `src/svr.rs`):** the SVR decode/report layout
  has not been confirmed against a real SVR transaction — "there is no real
  fixture in the repo." First run live with `SVR_DEBUG_HINTS=1`, capture one real
  SVR update, confirm the decode, THEN trust auto-submission. Downside if wrong
  is bounded: a mis-built bundle just isn't included by Flashbots (no gas lost).
- Next steps: widen `SVR_FEEDS` (currently 1); stand up `mp-svr.service`; add
  `/svr` dashboard tab (bundle attempts, hints seen, fills).

## Lane 2 — L2 port (Base / Arbitrum)  (biggest reward; GATED on on-chain spend)

Thin competition, cheap gas, sequencer-ordered (no gas war). Real work:

1. **Deploy `AaveV3Liquidator` on the L2** — irreversible, costs gas. **GATE: needs explicit go + a funded signer on that chain.**
2. Aave V3 L2 pool/oracle/data-provider addresses → config (see address wiring below).
3. `src/exec/broadcast.rs` currently ignores `chain_id` (`let _ = chain_id;`) and
   assumes Flashbots (mainnet-only). Add a **direct-sequencer submission path**
   for L2 (public RPC `eth_sendRawTransaction`, no bundle relay).
4. Flash-loan source on the L2 (Aave V3 L2 flash loans; confirm premium bps).
5. `mp-l2.service` + `/l2` dashboard tab.

## Lane 3 — Exotic collateral  (medium; mainnet, no new infra)

Edge = swap-routing coverage on collateral the pro bots skip, not speed.
Resume `feat/exotic-collateral-swap` (sUSDe). Won by being able to unwind
collateral others can't. `mp-exotic.service` + `/exotic` dashboard tab (or a
filtered view of the mainnet keeper running live only on exotic-collateral
positions).

## Address wiring (to confirm during build)

Mainnet Aave pool/oracle are resolved at runtime (surfaced in `/api/liquidations`
as `pool_address`/`oracle_address`), not hardcoded in `src/` — so per-chain
address config is the main plumbing task for the L2 lane. `EXEC_CHAIN_ID` is
already threaded through `src/exec/*`.

## Sequencing

1. **SVR live (config-only)** — stand up `mp-svr.service` in live with
   `SVR_DEBUG_HINTS=1`, validate one real decode, then trust. ← start here
2. **Exotic** — finish the swap branch, run as a mainnet live instance scoped to
   exotic collateral.
3. **L2** — scope + confirm the contract deploy (funds gate), add the sequencer
   broadcast path, deploy `mp-l2.service`.

Mainnet `mempolscan.service` stays `dry_run` throughout.

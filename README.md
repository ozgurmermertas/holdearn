# Pazar Float — escrow that earns while the parcel travels

Marketplace escrow on Solana where the locked payment sits in a tokenized-Treasury
asset (Ondo USDY) instead of idle USDC. When the buyer confirms delivery, the seller
gets the full order price and the yield earned during escrow is split between buyer,
seller and the protocol. Ported and redesigned from our Monad Blitz project *Pazar*;
idea inspired by Stellar's "yield up to the second you pay" builds (tesouro.pix).

## Layout

- `programs/pazar_float` — Anchor program
- `docs/index.html` — demo site (served by GitHub Pages from `/docs`)

## Flow (one transaction per user action)

| User action | Transaction contents |
|---|---|
| Buyer pays | Jupiter swap USDC → USDY, then `create_and_fund` (vault PDA locks USDY, Pyth price recorded) |
| Waiting | USDY accrues Treasury yield through its rising price; nothing to do |
| Buyer confirms delivery | `release` (seller made whole at current Pyth price, leftover yield split), then optional Jupiter swaps USDY → USDC for each party |
| Seller cancels / deadline passes | `refund` (buyer gets the whole vault, yield included) |

Swaps stay outside the program so it has no Jupiter CPI to maintain; the client
composes them into the same transaction, so each step is still atomic.

## Accounts

- `Config` PDA `["config"]`: admin, yield mint, treasury, `fee_bps`, `buyer_share_bps`, Pyth feed id
- `Order` PDA `["order", buyer, order_id]`: buyer, seller, price in USDC units, USDY deposited, entry price, deadline
- Vault token account PDA `["vault", order]`, authority = `Order`

## Settlement math

```
needed  = ceil(price_usdc / usdy_price_now)   // USDY that covers the order price
earned  = deposited - needed                  // only the surplus counts as yield
fee     = earned * fee_bps / 10000
buyer   = earned * buyer_share_bps / 10000
seller  = deposited - fee - buyer             // = needed + seller's share
```
If USDY's price falls during escrow (`needed >= deposited`), the seller takes the
whole vault and there is no yield to split. The deposit check in `create_and_fund`
requires the locked USDY to be worth at least the order price at entry.

Pure math is unit-tested (`cargo test -p pazar_float`). Example from the tests: a
$250 order, USDY moving $1.1230 → $1.1273 (≈30 days at 4.65% APY), split 10% fee /
40% buyer / 50% seller: seller receives $250.48, buyer $0.38, protocol $0.10.

## Build & deploy (devnet)

```bash
anchor keys sync          # replace the placeholder program id
anchor build
anchor deploy --provider.cluster devnet
```
Then call `initialize_config` with the USDY mint, your treasury wallet, fee/buyer
split and the Pyth USDY/USD feed id (look it up on pyth.network/price-feeds).

## Status — what is real and what is not

- Program: written, math unit-tested in isolation. **Not yet compiled against
  Anchor or deployed** — run `anchor build` and fix any compile issues first.
- USDY yield, Jupiter routes and Pyth feeds exist on Solana mainnet; on devnet use
  a mock 6-decimal mint and a Pyth devnet feed, or a mock price account.
- Demo site: simulated transactions, clearly labelled.

## Known limits

- Short escrows earn little: two swaps can cost more than a few days of yield.
  Break-even is roughly `2 × swap_cost / (APY / 365)` days; pooling orders fixes this.
- USDY is not available to U.S. persons; minting needs KYC (secondary-market DEX
  purchases are what this design uses).
- No pause switch, no dispute arbitration yet.

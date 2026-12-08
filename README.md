<p><img src="docs/logo.svg" alt="HoldEarn" height="56"></p>

# HoldEarn — escrow that earns while the parcel travels

**Live demo:** https://ozgurmermertas.github.io/holdearn/

Marketplace escrow on Solana where the locked payment sits in a yield-bearing token
(Ondo USDY, backed by short-term U.S. Treasuries and bank deposits) instead of idle
USDC. The seller receives tokens worth the full order price at release; the yield
earned during escrow is split between seller, buyer and protocol. Ported and
redesigned from our Monad Blitz project *Pazar*.

## Layout

- `programs/hold_earn/src/lib.rs` — Anchor program (accounts, instructions, checks)
- `programs/hold_earn/src/math.rs` — settlement math, plain Rust, unit-tested on its own
- `docs/index.html` — demo site (served by GitHub Pages from `/docs`)

## Added during this hackathon

Everything in this repository: the Solana program, the settlement math and tests,
and the demo site. From *Pazar* (Monad Blitz) we kept the marketplace idea and name.

## Order lifecycle

| State | Action | Who signs | Condition |
|---|---|---|---|
| — | `create_and_fund` | Buyer | ship-by deadline 1 h – 90 days ahead; locks exactly the USDY that covers the price |
| Funded | `mark_shipped` | Seller | before the deadline (also counts as accepting the order) |
| Funded | `refund` | Buyer | seller never shipped and the deadline passed |
| Shipped | `dispute` | Buyer | inside the confirm window after shipping |
| any | `release` | Buyer | any time |
| Shipped | `release` | anyone (seller, keeper) | confirm window over, no dispute |
| Disputed | `release` or `refund` | Config admin | admin decides |
| any | `refund` | Seller | any time (seller cancels) |

Silence after delivery means acceptance: a buyer who never confirms cannot keep the
goods and reclaim the money. `refund` needs no oracle, so a buyer can always exit
an unshipped order even if the price feed is down.

## One transaction per user action

| User action | Transaction contents |
|---|---|
| Buyer pays | Pyth price update, Jupiter swap USDC → USDY, `create_and_fund` |
| Seller ships | `mark_shipped` |
| Release | Pyth price update, `release`, then optional Jupiter swap USDY → USDC per party |
| Cancel / dispute | `refund` / `dispute` |

Swaps stay outside the program so it has no router to maintain. If a payment
transaction gets too large (price update + swap + our instruction), post the
Pyth update in a separate transaction first.

## Accounts

- `Config` PDA `["config"]`: admin, yield mint, treasury, `fee_bps`, `buyer_share_bps`, `confirm_window`, Pyth feed id
- `Order` PDA `["order", buyer, order_id]`: buyer, seller, price in USDC units, USDY deposited, entry price, deadline, `shipped_at`, `disputed`
- Vault token account PDA `["vault", order]`, authority = `Order`

## Settlement math (`math.rs`)

```
px      = pyth_price - confidence              // lower bound, never short-changes the seller
needed  = ceil(price_usdc / px)                // USDY that covers the order price now
earned  = vault.amount - needed                // only the surplus is yield
fee     = earned * fee_bps / 10000
buyer   = earned * buyer_share_bps / 10000
seller  = vault.amount - fee - buyer           // = needed + seller's share
```
- At funding the program takes exactly `needed` at the entry price (the buyer passes a
  maximum for slippage), so a swap buffer is never mistaken for yield.
- The split uses the vault's actual balance, so a stray token sent to the vault cannot
  block closing it.
- If USDY's price falls during escrow, the seller takes the whole vault (worth slightly
  less than the price) and there is nothing to split. With the NAV-based feed below
  this is rare, but it is not impossible.

Tests: `rustc --edition 2021 --test -C overflow-checks=on programs/hold_earn/src/math.rs -o /tmp/math && /tmp/math`
(or `cargo test -p hold_earn`). They cover payouts always summing to the vault, the
seller being made whole whenever the price did not fall, minimal rounding, bps and
exponent bounds, no panics on extreme inputs, donated dust, and 200,000 random cases.

Example: a $2,000 order at USDY $1.16 (NAV), released on day 20 at 3.77% APY,
split 10% protocol / 40% buyer / 50% seller → seller $2,002.03, buyer $1.62,
protocol $0.41, before swap costs.

## Security

- `initialize_config` can only be called by the program's upgrade authority, so nobody
  can front-run the deploy and point the treasury at themselves.
- Pyth: price must be ≤ 120 s old, for the configured feed id, with a confidence band
  under 0.5%; the lower bound is used.
- Seller and buyer must differ; all PDAs are checked against their seeds; token account
  owners are checked for buyer, seller and treasury.
- Trust assumptions: one admin key settles disputes; the program's upgrade authority
  can change the code; Ondo keeps freeze authority over USDY.

## Build & deploy (devnet)

```bash
anchor keys sync                      # replace the placeholder program id
cargo generate-lockfile
cargo tree -d | grep -E "anchor-lang|solana-program"
# pythnet-sdk (a Pyth dependency) floats to a newer anchor-lang; pin it back:
cargo update -p anchor-lang@<1.x version shown> --precise 0.31.1
cargo update -p solana-program@<newest version shown> --precise <the 2.x version already locked>
anchor build                          # commit Cargo.lock once it builds
anchor deploy --provider.cluster devnet
```
Then call `initialize_config` from the deploying wallet with the yield mint, treasury
wallet, fee and buyer split, confirm window (7 days in production; e.g. 120 s for a
devnet demo) and the Pyth feed id. On mainnet use the **USDY/USD redemption-rate
(NAV) feed**, `Crypto.USDY/USD.RR` — id
`e3d1723999820435ebab53003a542ff26847720692af92523eea613a9a28d500` (from Pyth's Hermes
metadata; check it on pyth.network/price-feeds before use). Devnet has no USDY: use a
mock 6-decimal mint and a mock price.

## Status — what is real and what is not

- Program: written for Anchor 0.31.1 and reviewed line by line against the Anchor and
  Pyth sources. **Not yet compiled or deployed** — run the build steps above first.
- Settlement math: compiled and unit-tested.
- Demo site: simulated transactions, price path and shipping events, clearly labelled.
  It runs the program's exact integer math in the browser.

## Compliance design

- Non-custodial: each payment sits in a vault owned by its order PDA; there is no admin
  withdraw. The admin can only release or refund a disputed order to its buyer or seller.
- Tied to a purchase: the deposit covers one order and nothing more; yield is a variable
  rebate that can be zero. No rate is promised.
- Pluggable asset: Config sets the yield mint and Pyth feed. USDY by default; a
  yield-off USDC mode is the plan where yield assets are not available.
- Eligibility: USDY is not available to U.S. persons or restricted jurisdictions. Buying
  it on a DEX skips Ondo's mint KYC but not its eligibility terms, so production needs
  geo-blocking and an eligibility attestation before deposits.
- Hackathon prototype; not legal or financial advice; no legal review yet.

## Known limits

- Short escrows earn little: two swaps can cost more than a week of yield. Break-even is
  roughly `2 × swap_cost / (APY / 365)` days (about 10 days at 0.05% per swap and 3.8%
  APY). Made-to-order goods, freelance milestones and export invoices fit best.
- USDY liquidity on Solana DEXes is thin; large orders need a pooled vault.
- Seller receives USDY; swapping to USDC is the seller's own step and cost.
- Single admin key for disputes; no partial refunds; no pause switch yet.

## Roadmap

- Pooled float vault: one swap serves many orders, sellers paid in USDC from a buffer.
- Seller-signed listings (seller sets price, ship-by and confirm window), partial
  settlements and a dispute bond; arbiter set or multisig instead of one admin key.
- Eligibility attestation (Solana Attestation Service) and a yield-off USDC mode.
- Blinks: pay for an order from a link.

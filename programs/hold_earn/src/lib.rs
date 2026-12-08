//! HoldEarn — yield-bearing marketplace escrow on Solana.
//!
//! While an order waits for delivery, the buyer's payment sits in the order
//! vault as a tokenized-Treasury asset (e.g. Ondo USDY) instead of idle USDC.
//! On delivery the seller receives the order price (in USD value) and the
//! yield earned during escrow is split between buyer, seller and protocol.
//!
//! The USDC <-> USDY swaps are NOT done here: the client puts a Jupiter swap
//! instruction in the same transaction, before `create_and_fund` and after
//! `release` / `refund`, so each user action stays atomic.

use anchor_lang::prelude::*;
use anchor_spl::token_interface::{
    self, CloseAccount, Mint, TokenAccount, TokenInterface, TransferChecked,
};
use pyth_solana_receiver_sdk::price_update::PriceUpdateV2;

// Replace with your own key: `anchor keys sync`
declare_id!("Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS");

pub const BPS: u128 = 10_000;
/// Oldest Pyth price we accept, in seconds.
pub const MAX_PRICE_AGE: u64 = 120;
/// Order price is in USDC base units (6 decimals); the yield token must match.
pub const DECIMALS: u8 = 6;

#[program]
pub mod hold_earn {
    use super::*;

    /// One-time setup by the platform.
    pub fn initialize_config(
        ctx: Context<InitializeConfig>,
        fee_bps: u16,
        buyer_share_bps: u16,
        price_feed_id: [u8; 32],
    ) -> Result<()> {
        require!(
            (fee_bps as u32) + (buyer_share_bps as u32) <= 10_000,
            HoldEarnError::BadBps
        );
        require!(ctx.accounts.yield_mint.decimals == DECIMALS, HoldEarnError::BadDecimals);

        let c = &mut ctx.accounts.config;
        c.admin = ctx.accounts.admin.key();
        c.yield_mint = ctx.accounts.yield_mint.key();
        c.treasury = ctx.accounts.treasury.key();
        c.fee_bps = fee_bps;
        c.buyer_share_bps = buyer_share_bps;
        c.price_feed_id = price_feed_id;
        c.bump = ctx.bumps.config;
        Ok(())
    }

    /// Buyer opens an order and locks yield tokens worth at least `price_usdc`.
    pub fn create_and_fund(
        ctx: Context<CreateAndFund>,
        order_id: u64,
        price_usdc: u64,
        yield_amount: u64,
        deadline: i64,
    ) -> Result<()> {
        require!(price_usdc > 0 && yield_amount > 0, HoldEarnError::ZeroAmount);
        let now = Clock::get()?.unix_timestamp;
        require!(deadline > now, HoldEarnError::BadDeadline);

        let px = read_price(&ctx.accounts.price_update, &ctx.accounts.config)?;
        let value = yield_to_usd(yield_amount, px)?;
        require!(value >= price_usdc as u128, HoldEarnError::Underfunded);

        token_interface::transfer_checked(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                TransferChecked {
                    from: ctx.accounts.buyer_ata.to_account_info(),
                    mint: ctx.accounts.yield_mint.to_account_info(),
                    to: ctx.accounts.vault.to_account_info(),
                    authority: ctx.accounts.buyer.to_account_info(),
                },
            ),
            yield_amount,
            DECIMALS,
        )?;

        let o = &mut ctx.accounts.order;
        o.buyer = ctx.accounts.buyer.key();
        o.seller = ctx.accounts.seller.key();
        o.order_id = order_id;
        o.price_usdc = price_usdc;
        o.yield_deposited = yield_amount;
        o.entry_price = px.price;
        o.entry_expo = px.expo;
        o.created_at = now;
        o.deadline = deadline;
        o.bump = ctx.bumps.order;
        o.vault_bump = ctx.bumps.vault;

        emit!(OrderFunded { order: o.key(), price_usdc, yield_amount, entry_price: px.price });
        Ok(())
    }

    /// Buyer confirms delivery. Seller gets the order price; yield is split.
    pub fn release(ctx: Context<Release>) -> Result<()> {
        let px = read_price(&ctx.accounts.price_update, &ctx.accounts.config)?;
        let o = &ctx.accounts.order;
        let c = &ctx.accounts.config;
        let s = split(o.yield_deposited, o.price_usdc, px, c.fee_bps, c.buyer_share_bps)?;

        let seeds: &[&[u8]] = &[
            b"order",
            o.buyer.as_ref(),
            &o.order_id.to_le_bytes(),
            &[o.bump],
        ];
        let signer = &[seeds];

        pay(&ctx.accounts.token_program, &ctx.accounts.vault, &ctx.accounts.yield_mint,
            &ctx.accounts.seller_ata, &ctx.accounts.order, signer, s.to_seller)?;
        pay(&ctx.accounts.token_program, &ctx.accounts.vault, &ctx.accounts.yield_mint,
            &ctx.accounts.buyer_ata, &ctx.accounts.order, signer, s.to_buyer)?;
        pay(&ctx.accounts.token_program, &ctx.accounts.vault, &ctx.accounts.yield_mint,
            &ctx.accounts.treasury_ata, &ctx.accounts.order, signer, s.to_treasury)?;

        close_vault(&ctx.accounts.token_program, &ctx.accounts.vault,
            &ctx.accounts.buyer.to_account_info(), &ctx.accounts.order, signer)?;

        emit!(OrderReleased {
            order: ctx.accounts.order.key(),
            to_seller: s.to_seller,
            to_buyer: s.to_buyer,
            to_treasury: s.to_treasury,
            exit_price: px.price,
        });
        Ok(())
    }

    /// Seller can cancel any time; buyer can reclaim after the deadline.
    /// The buyer gets everything back, yield included.
    pub fn refund(ctx: Context<Refund>) -> Result<()> {
        let o = &ctx.accounts.order;
        let caller = ctx.accounts.caller.key();
        let now = Clock::get()?.unix_timestamp;
        let allowed = caller == o.seller || (caller == o.buyer && now >= o.deadline);
        require!(allowed, HoldEarnError::RefundNotAllowed);

        let seeds: &[&[u8]] = &[
            b"order",
            o.buyer.as_ref(),
            &o.order_id.to_le_bytes(),
            &[o.bump],
        ];
        let signer = &[seeds];
        let amount = ctx.accounts.vault.amount;

        pay(&ctx.accounts.token_program, &ctx.accounts.vault, &ctx.accounts.yield_mint,
            &ctx.accounts.buyer_ata, &ctx.accounts.order, signer, amount)?;
        close_vault(&ctx.accounts.token_program, &ctx.accounts.vault,
            &ctx.accounts.buyer.to_account_info(), &ctx.accounts.order, signer)?;

        emit!(OrderRefunded { order: ctx.accounts.order.key(), amount });
        Ok(())
    }
}

// ---------- math (pure, unit-tested below) ----------

#[derive(Clone, Copy, Debug)]
pub struct Px {
    pub price: i64,
    pub expo: i32,
}

#[derive(Debug, PartialEq)]
pub struct Split {
    pub to_seller: u64,
    pub to_buyer: u64,
    pub to_treasury: u64,
}

fn pow10(e: u32) -> Result<u128> {
    10u128.checked_pow(e).ok_or(error!(HoldEarnError::MathOverflow))
}

/// USD value (USDC base units) of `amount` yield-token base units.
/// Both tokens use 6 decimals, so only the price exponent matters.
pub fn yield_to_usd(amount: u64, px: Px) -> Result<u128> {
    require!(px.price > 0 && px.expo <= 0, HoldEarnError::BadPrice);
    let v = (amount as u128)
        .checked_mul(px.price as u128)
        .ok_or(error!(HoldEarnError::MathOverflow))?;
    Ok(v / pow10((-px.expo) as u32)?)
}

/// Yield tokens needed to cover `usd` (USDC base units), rounded up.
pub fn usd_to_yield_ceil(usd: u64, px: Px) -> Result<u128> {
    require!(px.price > 0 && px.expo <= 0, HoldEarnError::BadPrice);
    let num = (usd as u128)
        .checked_mul(pow10((-px.expo) as u32)?)
        .ok_or(error!(HoldEarnError::MathOverflow))?;
    let p = px.price as u128;
    Ok((num + p - 1) / p)
}

/// Seller is made whole first. Only what is left over counts as yield.
/// If the price fell (no yield), the seller takes the whole vault.
pub fn split(deposited: u64, price_usdc: u64, px: Px, fee_bps: u16, buyer_bps: u16) -> Result<Split> {
    let needed = usd_to_yield_ceil(price_usdc, px)?;
    let dep = deposited as u128;
    if needed >= dep {
        return Ok(Split { to_seller: deposited, to_buyer: 0, to_treasury: 0 });
    }
    let earned = dep - needed;
    let fee = earned * fee_bps as u128 / BPS;
    let buyer = earned * buyer_bps as u128 / BPS;
    let seller = dep - fee - buyer;
    Ok(Split { to_seller: seller as u64, to_buyer: buyer as u64, to_treasury: fee as u64 })
}

fn read_price(pu: &Account<PriceUpdateV2>, c: &Config) -> Result<Px> {
    let p = pu
        .get_price_no_older_than(&Clock::get()?, MAX_PRICE_AGE, &c.price_feed_id)
        .map_err(|_| error!(HoldEarnError::StalePrice))?;
    Ok(Px { price: p.price, expo: p.exponent })
}

fn pay<'info>(
    tp: &Interface<'info, TokenInterface>,
    vault: &InterfaceAccount<'info, TokenAccount>,
    mint: &InterfaceAccount<'info, Mint>,
    to: &InterfaceAccount<'info, TokenAccount>,
    order: &Account<'info, Order>,
    signer: &[&[&[u8]]],
    amount: u64,
) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    token_interface::transfer_checked(
        CpiContext::new_with_signer(
            tp.to_account_info(),
            TransferChecked {
                from: vault.to_account_info(),
                mint: mint.to_account_info(),
                to: to.to_account_info(),
                authority: order.to_account_info(),
            },
            signer,
        ),
        amount,
        DECIMALS,
    )
}

fn close_vault<'info>(
    tp: &Interface<'info, TokenInterface>,
    vault: &InterfaceAccount<'info, TokenAccount>,
    rent_to: &AccountInfo<'info>,
    order: &Account<'info, Order>,
    signer: &[&[&[u8]]],
) -> Result<()> {
    token_interface::close_account(CpiContext::new_with_signer(
        tp.to_account_info(),
        CloseAccount {
            account: vault.to_account_info(),
            destination: rent_to.clone(),
            authority: order.to_account_info(),
        },
        signer,
    ))
}

// ---------- accounts ----------

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    pub yield_mint: Pubkey,
    pub treasury: Pubkey,
    pub fee_bps: u16,
    pub buyer_share_bps: u16,
    pub price_feed_id: [u8; 32],
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct Order {
    pub buyer: Pubkey,
    pub seller: Pubkey,
    pub order_id: u64,
    pub price_usdc: u64,
    pub yield_deposited: u64,
    pub entry_price: i64,
    pub entry_expo: i32,
    pub created_at: i64,
    pub deadline: i64,
    pub bump: u8,
    pub vault_bump: u8,
}

#[derive(Accounts)]
pub struct InitializeConfig<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Config::INIT_SPACE, seeds = [b"config"], bump)]
    pub config: Account<'info, Config>,
    pub yield_mint: InterfaceAccount<'info, Mint>,
    /// CHECK: wallet that owns the treasury token account; only stored.
    pub treasury: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(order_id: u64)]
pub struct CreateAndFund<'info> {
    #[account(mut)]
    pub buyer: Signer<'info>,
    /// CHECK: seller wallet, only stored on the order.
    pub seller: UncheckedAccount<'info>,
    #[account(seeds = [b"config"], bump = config.bump, has_one = yield_mint)]
    pub config: Account<'info, Config>,
    #[account(
        init, payer = buyer, space = 8 + Order::INIT_SPACE,
        seeds = [b"order", buyer.key().as_ref(), &order_id.to_le_bytes()], bump
    )]
    pub order: Account<'info, Order>,
    #[account(
        init, payer = buyer,
        seeds = [b"vault", order.key().as_ref()], bump,
        token::mint = yield_mint, token::authority = order, token::token_program = token_program
    )]
    pub vault: InterfaceAccount<'info, TokenAccount>,
    #[account(mut, token::mint = yield_mint, token::authority = buyer)]
    pub buyer_ata: InterfaceAccount<'info, TokenAccount>,
    pub yield_mint: InterfaceAccount<'info, Mint>,
    pub price_update: Account<'info, PriceUpdateV2>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Release<'info> {
    /// Only the buyer confirms delivery.
    #[account(mut)]
    pub buyer: Signer<'info>,
    #[account(seeds = [b"config"], bump = config.bump, has_one = yield_mint)]
    pub config: Account<'info, Config>,
    #[account(mut, has_one = buyer, close = buyer)]
    pub order: Account<'info, Order>,
    #[account(mut, seeds = [b"vault", order.key().as_ref()], bump = order.vault_bump)]
    pub vault: InterfaceAccount<'info, TokenAccount>,
    #[account(mut, token::mint = yield_mint, token::authority = buyer)]
    pub buyer_ata: InterfaceAccount<'info, TokenAccount>,
    #[account(mut, token::mint = yield_mint, constraint = seller_ata.owner == order.seller @ HoldEarnError::WrongOwner)]
    pub seller_ata: InterfaceAccount<'info, TokenAccount>,
    #[account(mut, token::mint = yield_mint, constraint = treasury_ata.owner == config.treasury @ HoldEarnError::WrongOwner)]
    pub treasury_ata: InterfaceAccount<'info, TokenAccount>,
    pub yield_mint: InterfaceAccount<'info, Mint>,
    pub price_update: Account<'info, PriceUpdateV2>,
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct Refund<'info> {
    pub caller: Signer<'info>,
    /// CHECK: rent and funds go back to the stored buyer.
    #[account(mut, address = order.buyer)]
    pub buyer: UncheckedAccount<'info>,
    #[account(seeds = [b"config"], bump = config.bump, has_one = yield_mint)]
    pub config: Account<'info, Config>,
    #[account(mut, close = buyer)]
    pub order: Account<'info, Order>,
    #[account(mut, seeds = [b"vault", order.key().as_ref()], bump = order.vault_bump)]
    pub vault: InterfaceAccount<'info, TokenAccount>,
    #[account(mut, token::mint = yield_mint, constraint = buyer_ata.owner == order.buyer @ HoldEarnError::WrongOwner)]
    pub buyer_ata: InterfaceAccount<'info, TokenAccount>,
    pub yield_mint: InterfaceAccount<'info, Mint>,
    pub token_program: Interface<'info, TokenInterface>,
}

// ---------- events & errors ----------

#[event]
pub struct OrderFunded { pub order: Pubkey, pub price_usdc: u64, pub yield_amount: u64, pub entry_price: i64 }
#[event]
pub struct OrderReleased { pub order: Pubkey, pub to_seller: u64, pub to_buyer: u64, pub to_treasury: u64, pub exit_price: i64 }
#[event]
pub struct OrderRefunded { pub order: Pubkey, pub amount: u64 }

#[error_code]
pub enum HoldEarnError {
    #[msg("fee_bps + buyer_share_bps must be <= 10000")] BadBps,
    #[msg("Yield token must have 6 decimals")] BadDecimals,
    #[msg("Amount must be > 0")] ZeroAmount,
    #[msg("Deadline must be in the future")] BadDeadline,
    #[msg("Deposit is worth less than the order price")] Underfunded,
    #[msg("Price is stale or for the wrong feed")] StalePrice,
    #[msg("Bad oracle price")] BadPrice,
    #[msg("Math overflow")] MathOverflow,
    #[msg("Only the seller, or the buyer after the deadline, can refund")] RefundNotAllowed,
    #[msg("Token account owner does not match")] WrongOwner,
}

#[cfg(test)]
mod tests {
    use super::*;
    // USDY at $1.1230 (price 112300000, expo -8)
    const PX0: Px = Px { price: 112_300_000, expo: -8 };

    #[test]
    fn value_roundtrip() {
        let need = usd_to_yield_ceil(250_000_000, PX0).unwrap(); // $250
        assert!(yield_to_usd(need as u64, PX0).unwrap() >= 250_000_000);
    }

    #[test]
    fn split_after_30_days() {
        let dep = usd_to_yield_ceil(250_000_000, PX0).unwrap() as u64;
        // price up ~0.38% (≈4.65% APY for 30 days)
        let px1 = Px { price: 112_729_000, expo: -8 };
        let s = split(dep, 250_000_000, px1, 1_000, 4_000).unwrap();
        assert_eq!(s.to_seller + s.to_buyer + s.to_treasury, dep);
        assert!(yield_to_usd(s.to_seller, px1).unwrap() >= 250_000_000);
        assert!(s.to_buyer > 0 && s.to_treasury > 0);
    }

    #[test]
    fn price_drop_seller_takes_all() {
        let dep = usd_to_yield_ceil(250_000_000, PX0).unwrap() as u64;
        let px1 = Px { price: 112_000_000, expo: -8 };
        let s = split(dep, 250_000_000, px1, 1_000, 4_000).unwrap();
        assert_eq!(s, Split { to_seller: dep, to_buyer: 0, to_treasury: 0 });
    }
}

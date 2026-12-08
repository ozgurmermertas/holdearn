//! HoldEarn — yield-bearing marketplace escrow on Solana.
//!
//! While an order waits for delivery, the buyer's payment sits in the order
//! vault as a yield-bearing token (Ondo USDY by default) instead of idle USDC.
//! The seller receives tokens worth the full order price at release; the yield
//! earned during escrow is split between buyer, seller and protocol.
//!
//! Lifecycle
//!   create_and_fund (buyer)  -> Funded
//!   mark_shipped    (seller) -> Shipped        (only before the deadline)
//!   dispute         (buyer)  -> Disputed       (only inside the confirm window)
//!   release: buyer any time | anyone once the confirm window passed without a
//!            dispute | admin if disputed
//!   refund:  seller any time | buyer if never shipped and the deadline passed |
//!            admin if disputed
//!
//! The USDC <-> USDY swaps are NOT done here: the client puts a Jupiter swap
//! instruction in the same transaction, so each user action stays atomic.

use anchor_lang::prelude::*;
use anchor_spl::token_interface::{
    self, CloseAccount, Mint, TokenAccount, TokenInterface, TransferChecked,
};
use pyth_solana_receiver_sdk::price_update::PriceUpdateV2;

pub mod math;
use math::{split, usd_to_yield_ceil, MathError, Px, BPS};

// Replace with your own key: `anchor keys sync`
declare_id!("Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS");

/// Oldest Pyth price we accept, in seconds.
pub const MAX_PRICE_AGE: u64 = 120;
/// Reject prices whose confidence band is wider than 0.5% of the price.
pub const MAX_CONF_BPS: u128 = 50;
/// Order price is in USDC base units (6 decimals); the yield token must match.
pub const DECIMALS: u8 = 6;
/// The deadline is the latest time the seller can mark the order shipped.
pub const MIN_DEADLINE_SECS: i64 = 60 * 60;
pub const MAX_ESCROW_SECS: i64 = 90 * 24 * 60 * 60;
pub const MAX_CONFIRM_WINDOW: i64 = 30 * 24 * 60 * 60;

#[program]
pub mod hold_earn {
    use super::*;

    /// One-time setup. Only the program's upgrade authority can call it, so
    /// nobody can front-run the deploy and set their own treasury.
    pub fn initialize_config(
        ctx: Context<InitializeConfig>,
        fee_bps: u16,
        buyer_share_bps: u16,
        confirm_window: i64,
        price_feed_id: [u8; 32],
    ) -> Result<()> {
        require!(
            (fee_bps as u128) + (buyer_share_bps as u128) <= BPS,
            HoldEarnError::BadBps
        );
        require!(
            confirm_window > 0 && confirm_window <= MAX_CONFIRM_WINDOW,
            HoldEarnError::BadWindow
        );
        require!(ctx.accounts.yield_mint.decimals == DECIMALS, HoldEarnError::BadDecimals);

        let c = &mut ctx.accounts.config;
        c.admin = ctx.accounts.admin.key();
        c.yield_mint = ctx.accounts.yield_mint.key();
        c.treasury = ctx.accounts.treasury.key();
        c.fee_bps = fee_bps;
        c.buyer_share_bps = buyer_share_bps;
        c.confirm_window = confirm_window;
        c.price_feed_id = price_feed_id;
        c.bump = ctx.bumps.config;
        Ok(())
    }

    /// Buyer opens an order and locks exactly enough yield tokens to cover
    /// `price_usdc` at the current price. `max_yield_amount` is a slippage
    /// limit: the program never takes more than it needs, so any extra stays
    /// in the buyer's wallet instead of being counted as yield later.
    pub fn create_and_fund(
        ctx: Context<CreateAndFund>,
        order_id: u64,
        price_usdc: u64,
        max_yield_amount: u64,
        deadline: i64,
    ) -> Result<()> {
        require!(price_usdc > 0, HoldEarnError::ZeroAmount);
        require_keys_neq!(
            ctx.accounts.seller.key(),
            ctx.accounts.buyer.key(),
            HoldEarnError::SellerIsBuyer
        );
        let now = Clock::get()?.unix_timestamp;
        require!(
            deadline >= now.saturating_add(MIN_DEADLINE_SECS)
                && deadline <= now.saturating_add(MAX_ESCROW_SECS),
            HoldEarnError::BadDeadline
        );

        let px = read_price(&ctx.accounts.price_update, &ctx.accounts.config)?;
        let need = m(usd_to_yield_ceil(price_usdc, px))?;
        let need = u64::try_from(need).map_err(|_| error!(HoldEarnError::MathOverflow))?;
        require!(need > 0 && need <= max_yield_amount, HoldEarnError::Underfunded);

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
            need,
            DECIMALS,
        )?;

        let o = &mut ctx.accounts.order;
        o.buyer = ctx.accounts.buyer.key();
        o.seller = ctx.accounts.seller.key();
        o.order_id = order_id;
        o.price_usdc = price_usdc;
        o.yield_deposited = need;
        o.entry_price = px.price;
        o.entry_expo = px.expo;
        o.created_at = now;
        o.deadline = deadline;
        o.shipped_at = 0;
        o.disputed = false;
        o.bump = ctx.bumps.order;
        o.vault_bump = ctx.bumps.vault;

        emit!(OrderFunded {
            order: o.key(),
            buyer: o.buyer,
            seller: o.seller,
            order_id,
            price_usdc,
            yield_amount: need,
            deadline,
        });
        Ok(())
    }

    /// Seller confirms the parcel left. This also counts as accepting the order.
    pub fn mark_shipped(ctx: Context<MarkShipped>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let o = &mut ctx.accounts.order;
        require!(o.shipped_at == 0 && now < o.deadline, HoldEarnError::BadState);
        o.shipped_at = now;
        emit!(OrderShipped { order: o.key(), shipped_at: now });
        Ok(())
    }

    /// Buyer objects inside the confirm window. Only the admin can settle after.
    pub fn dispute(ctx: Context<Dispute>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let window = ctx.accounts.config.confirm_window;
        let o = &mut ctx.accounts.order;
        require!(
            o.shipped_at > 0 && !o.disputed && now < o.shipped_at.saturating_add(window),
            HoldEarnError::BadState
        );
        o.disputed = true;
        emit!(OrderDisputed { order: o.key() });
        Ok(())
    }

    /// Pay the seller the full price and split the yield.
    pub fn release(ctx: Context<Release>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let c = &ctx.accounts.config;
        let o = &ctx.accounts.order;
        let caller = ctx.accounts.caller.key();

        let window_over =
            o.shipped_at > 0 && now >= o.shipped_at.saturating_add(c.confirm_window);
        let allowed = caller == o.buyer
            || (window_over && !o.disputed)
            || (o.disputed && caller == c.admin);
        require!(allowed, HoldEarnError::ReleaseNotAllowed);

        let px = read_price(&ctx.accounts.price_update, c)?;
        // Split what is actually in the vault, so a stray deposit cannot block closing.
        let s = m(split(ctx.accounts.vault.amount, o.price_usdc, px, c.fee_bps, c.buyer_share_bps))?;

        let order_id = o.order_id.to_le_bytes();
        let seeds: &[&[u8]] = &[b"order", o.buyer.as_ref(), &order_id, &[o.bump]];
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
            by: caller,
            to_seller: s.to_seller,
            to_buyer: s.to_buyer,
            to_treasury: s.to_treasury,
            exit_price: px.price,
        });
        Ok(())
    }

    /// Return the whole vault, yield included, to the buyer.
    /// Needs no price, so it works even if the oracle is down.
    pub fn refund(ctx: Context<Refund>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let c = &ctx.accounts.config;
        let o = &ctx.accounts.order;
        let caller = ctx.accounts.caller.key();

        let allowed = caller == o.seller
            || (caller == o.buyer && o.shipped_at == 0 && now >= o.deadline)
            || (o.disputed && caller == c.admin);
        require!(allowed, HoldEarnError::RefundNotAllowed);

        let order_id = o.order_id.to_le_bytes();
        let seeds: &[&[u8]] = &[b"order", o.buyer.as_ref(), &order_id, &[o.bump]];
        let signer = &[seeds];
        let amount = ctx.accounts.vault.amount;

        pay(&ctx.accounts.token_program, &ctx.accounts.vault, &ctx.accounts.yield_mint,
            &ctx.accounts.buyer_ata, &ctx.accounts.order, signer, amount)?;
        close_vault(&ctx.accounts.token_program, &ctx.accounts.vault,
            &ctx.accounts.buyer.to_account_info(), &ctx.accounts.order, signer)?;

        emit!(OrderRefunded { order: ctx.accounts.order.key(), by: caller, amount });
        Ok(())
    }
}

// ---------- helpers ----------

fn m<T>(r: core::result::Result<T, MathError>) -> Result<T> {
    r.map_err(|e| match e {
        MathError::BadPrice => error!(HoldEarnError::BadPrice),
        MathError::Overflow => error!(HoldEarnError::MathOverflow),
        MathError::BadBps => error!(HoldEarnError::BadBps),
    })
}

/// Fresh Pyth price for the configured feed, valued at its lower bound
/// (price - conf). Using the lower bound means the buyer deposits enough at
/// entry and the seller is never short-changed at release.
fn read_price(pu: &Account<PriceUpdateV2>, c: &Config) -> Result<Px> {
    let p = pu
        .get_price_no_older_than(&Clock::get()?, MAX_PRICE_AGE, &c.price_feed_id)
        .map_err(|_| error!(HoldEarnError::StalePrice))?;
    require!(p.price > 0 && p.exponent <= 0 && p.exponent >= math::MIN_EXPO, HoldEarnError::BadPrice);
    let v = p.price as u128;
    let conf = p.conf as u128;
    require!(conf * BPS <= v * MAX_CONF_BPS, HoldEarnError::WideConfidence);
    Ok(Px { price: (v - conf) as i64, expo: p.exponent })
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
    pub confirm_window: i64,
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
    /// 0 until the seller marks the order shipped.
    pub shipped_at: i64,
    pub disputed: bool,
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
    #[account(constraint = program.programdata_address()? == Some(program_data.key()) @ HoldEarnError::Unauthorized)]
    pub program: Program<'info, crate::program::HoldEarn>,
    #[account(constraint = program_data.upgrade_authority_address == Some(admin.key()) @ HoldEarnError::Unauthorized)]
    pub program_data: Account<'info, ProgramData>,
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
pub struct MarkShipped<'info> {
    pub seller: Signer<'info>,
    #[account(
        mut, has_one = seller,
        seeds = [b"order", order.buyer.as_ref(), &order.order_id.to_le_bytes()], bump = order.bump
    )]
    pub order: Account<'info, Order>,
}

#[derive(Accounts)]
pub struct Dispute<'info> {
    pub buyer: Signer<'info>,
    #[account(seeds = [b"config"], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(
        mut, has_one = buyer,
        seeds = [b"order", order.buyer.as_ref(), &order.order_id.to_le_bytes()], bump = order.bump
    )]
    pub order: Account<'info, Order>,
}

#[derive(Accounts)]
pub struct Release<'info> {
    /// Buyer, anyone after the confirm window, or the admin in a dispute.
    pub caller: Signer<'info>,
    /// CHECK: receives the closed accounts' rent; must be the stored buyer.
    #[account(mut, address = order.buyer @ HoldEarnError::WrongOwner)]
    pub buyer: UncheckedAccount<'info>,
    #[account(seeds = [b"config"], bump = config.bump, has_one = yield_mint)]
    pub config: Account<'info, Config>,
    #[account(
        mut, close = buyer,
        seeds = [b"order", order.buyer.as_ref(), &order.order_id.to_le_bytes()], bump = order.bump
    )]
    pub order: Account<'info, Order>,
    #[account(mut, seeds = [b"vault", order.key().as_ref()], bump = order.vault_bump)]
    pub vault: InterfaceAccount<'info, TokenAccount>,
    #[account(mut, token::mint = yield_mint, constraint = buyer_ata.owner == order.buyer @ HoldEarnError::WrongOwner)]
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
    /// Seller, buyer (never shipped, past deadline) or the admin in a dispute.
    pub caller: Signer<'info>,
    /// CHECK: funds and rent go back to the stored buyer.
    #[account(mut, address = order.buyer @ HoldEarnError::WrongOwner)]
    pub buyer: UncheckedAccount<'info>,
    #[account(seeds = [b"config"], bump = config.bump, has_one = yield_mint)]
    pub config: Account<'info, Config>,
    #[account(
        mut, close = buyer,
        seeds = [b"order", order.buyer.as_ref(), &order.order_id.to_le_bytes()], bump = order.bump
    )]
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
pub struct OrderFunded {
    pub order: Pubkey,
    pub buyer: Pubkey,
    pub seller: Pubkey,
    pub order_id: u64,
    pub price_usdc: u64,
    pub yield_amount: u64,
    pub deadline: i64,
}
#[event]
pub struct OrderShipped { pub order: Pubkey, pub shipped_at: i64 }
#[event]
pub struct OrderDisputed { pub order: Pubkey }
#[event]
pub struct OrderReleased {
    pub order: Pubkey,
    pub by: Pubkey,
    pub to_seller: u64,
    pub to_buyer: u64,
    pub to_treasury: u64,
    pub exit_price: i64,
}
#[event]
pub struct OrderRefunded { pub order: Pubkey, pub by: Pubkey, pub amount: u64 }

#[error_code]
pub enum HoldEarnError {
    #[msg("fee_bps + buyer_share_bps must be <= 10000")] BadBps,
    #[msg("Confirm window must be between 1 second and 30 days")] BadWindow,
    #[msg("Yield token must have 6 decimals")] BadDecimals,
    #[msg("Only the program's upgrade authority can initialize")] Unauthorized,
    #[msg("Amount must be > 0")] ZeroAmount,
    #[msg("Seller and buyer must differ")] SellerIsBuyer,
    #[msg("Deadline must be 1 hour to 90 days from now")] BadDeadline,
    #[msg("max_yield_amount does not cover the order price")] Underfunded,
    #[msg("Price is stale or for the wrong feed")] StalePrice,
    #[msg("Bad oracle price")] BadPrice,
    #[msg("Oracle confidence band too wide")] WideConfidence,
    #[msg("Math overflow")] MathOverflow,
    #[msg("Action not allowed in this order state")] BadState,
    #[msg("Only the buyer, anyone after the confirm window, or the admin in a dispute can release")] ReleaseNotAllowed,
    #[msg("Only the seller, the buyer if never shipped after the deadline, or the admin in a dispute can refund")] RefundNotAllowed,
    #[msg("Token account owner does not match")] WrongOwner,
}

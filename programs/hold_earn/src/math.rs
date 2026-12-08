//! Pure settlement math. No Anchor imports, so it compiles and tests on its own:
//! `rustc --edition 2021 --test -C overflow-checks=on src/math.rs && ./math`

pub const BPS: u128 = 10_000;
/// Pyth exponents we accept: 10^0 .. 10^-18.
pub const MIN_EXPO: i32 = -18;

#[derive(Clone, Copy, Debug, PartialEq)]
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

#[derive(Debug, PartialEq)]
pub enum MathError {
    BadPrice,
    Overflow,
    BadBps,
}

fn scale(expo: i32) -> Result<u128, MathError> {
    // Check the range before negating, so i32::MIN cannot overflow.
    if expo > 0 || expo < MIN_EXPO {
        return Err(MathError::BadPrice);
    }
    10u128.checked_pow((-expo) as u32).ok_or(MathError::Overflow)
}

fn price(px: Px) -> Result<u128, MathError> {
    if px.price <= 0 {
        return Err(MathError::BadPrice);
    }
    Ok(px.price as u128)
}

/// USD value (USDC base units, 6 decimals) of `amount` yield-token base units (6 decimals).
pub fn yield_to_usd(amount: u64, px: Px) -> Result<u128, MathError> {
    let p = price(px)?;
    let s = scale(px.expo)?;
    let v = (amount as u128).checked_mul(p).ok_or(MathError::Overflow)?;
    Ok(v / s)
}

/// Smallest amount of yield tokens worth at least `usd` (rounded up).
pub fn usd_to_yield_ceil(usd: u64, px: Px) -> Result<u128, MathError> {
    let p = price(px)?;
    let s = scale(px.expo)?;
    let num = (usd as u128).checked_mul(s).ok_or(MathError::Overflow)?;
    Ok((num + p - 1) / p)
}

/// Split the vault at release.
/// The seller is made whole first (tokens worth the order price at `px`).
/// Only what is left over counts as yield and is shared by bps.
/// If the price fell so far that the vault no longer covers the price, the
/// seller takes the whole vault and there is no yield to share.
pub fn split(vault: u64, price_usdc: u64, px: Px, fee_bps: u16, buyer_bps: u16) -> Result<Split, MathError> {
    if fee_bps as u128 + buyer_bps as u128 > BPS {
        return Err(MathError::BadBps);
    }
    let needed = usd_to_yield_ceil(price_usdc, px)?;
    let dep = vault as u128;
    if needed >= dep {
        return Ok(Split { to_seller: vault, to_buyer: 0, to_treasury: 0 });
    }
    let earned = dep - needed;
    let fee = earned * fee_bps as u128 / BPS;
    let buyer = earned * buyer_bps as u128 / BPS;
    let seller = dep - fee - buyer;
    Ok(Split { to_seller: seller as u64, to_buyer: buyer as u64, to_treasury: fee as u64 })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// USDY NAV ≈ $1.16 (rwa.xyz, Dec 2026), Pyth-style price with expo -8.
    const PX0: Px = Px { price: 116_000_000, expo: -8 };
    const ORDER: u64 = 250_000_000; // $250
    /// 30 days at 3.77% APY: 1.16 * 1.0377^(30/365) ≈ 1.163529
    const PX30: Px = Px { price: 116_352_900, expo: -8 };

    fn deposit(price: u64, px: Px) -> u64 {
        usd_to_yield_ceil(price, px).unwrap() as u64
    }

    #[test]
    fn ceil_is_minimal_and_sufficient() {
        let n = deposit(ORDER, PX0);
        assert!(yield_to_usd(n, PX0).unwrap() >= ORDER as u128);
        assert!(yield_to_usd(n - 1, PX0).unwrap() < ORDER as u128);
    }

    #[test]
    fn thirty_days_split() {
        let dep = deposit(ORDER, PX0);
        let s = split(dep, ORDER, PX30, 1_000, 4_000).unwrap();
        assert_eq!(s.to_seller + s.to_buyer + s.to_treasury, dep);
        assert!(yield_to_usd(s.to_seller, PX30).unwrap() >= ORDER as u128);
        assert!(s.to_buyer > 0 && s.to_treasury > 0);
        // total yield ≈ $0.76 at 3.77% for 30 days
        let y = yield_to_usd(dep, PX30).unwrap() - ORDER as u128;
        assert!(y > 700_000 && y < 820_000, "yield {}", y);
    }

    #[test]
    fn no_time_no_yield() {
        let dep = deposit(ORDER, PX0);
        let s = split(dep, ORDER, PX0, 1_000, 4_000).unwrap();
        assert_eq!(s, Split { to_seller: dep, to_buyer: 0, to_treasury: 0 });
    }

    #[test]
    fn price_drop_seller_takes_all() {
        let dep = deposit(ORDER, PX0);
        let s = split(dep, ORDER, Px { price: 115_500_000, expo: -8 }, 1_000, 4_000).unwrap();
        assert_eq!(s, Split { to_seller: dep, to_buyer: 0, to_treasury: 0 });
    }

    #[test]
    fn donated_dust_is_paid_out() {
        // vault.amount includes 1 unit someone sent in: everything must still leave the vault
        let dep = deposit(ORDER, PX0) + 1;
        let s = split(dep, ORDER, PX0, 1_000, 4_000).unwrap();
        assert_eq!(s.to_seller + s.to_buyer + s.to_treasury, dep);
    }

    #[test]
    fn bps_bounds() {
        let dep = deposit(ORDER, PX0);
        for (f, b) in [(0, 0), (10_000, 0), (0, 10_000), (5_000, 5_000), (1_000, 4_000)] {
            let s = split(dep, ORDER, PX30, f, b).unwrap();
            assert_eq!(s.to_seller + s.to_buyer + s.to_treasury, dep);
        }
        assert_eq!(split(dep, ORDER, PX30, 10_000, 1), Err(MathError::BadBps));
    }

    #[test]
    fn bad_prices_error_not_panic() {
        assert_eq!(yield_to_usd(1, Px { price: 0, expo: -8 }), Err(MathError::BadPrice));
        assert_eq!(yield_to_usd(1, Px { price: -5, expo: -8 }), Err(MathError::BadPrice));
        assert_eq!(yield_to_usd(1, Px { price: 1, expo: 3 }), Err(MathError::BadPrice));
        assert_eq!(yield_to_usd(1, Px { price: 1, expo: -19 }), Err(MathError::BadPrice));
        assert_eq!(yield_to_usd(1, Px { price: 1, expo: i32::MIN }), Err(MathError::BadPrice));
        assert!(usd_to_yield_ceil(u64::MAX, Px { price: i64::MAX, expo: -18 }).is_ok());
        assert!(yield_to_usd(u64::MAX, Px { price: i64::MAX, expo: -18 }).is_ok());
    }

    #[test]
    fn expo_invariance() {
        let a = Px { price: 116_000_000, expo: -8 };
        let b = Px { price: 1_160_000_000_000, expo: -12 };
        let dep = deposit(ORDER, a);
        assert_eq!(dep, deposit(ORDER, b));
        assert_eq!(split(dep + 5_000, ORDER, a, 1_000, 4_000), split(dep + 5_000, ORDER, b, 1_000, 4_000));
    }

    #[test]
    fn properties_random() {
        // Deterministic LCG: no external crates.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            x >> 11
        };
        for _ in 0..200_000 {
            let expo = -((next() % 13) as i32) - 2; // -2 .. -14
            let s = 10u64.pow((-expo) as u32);
            let p0 = (next() % (50_000 * s)).max(1) as i64; // up to $50k
            let order = (next() % 1_000_000_000_000).max(1); // up to $1M
            let px0 = Px { price: p0, expo };
            let dep = match usd_to_yield_ceil(order, px0) {
                Ok(d) if d <= u64::MAX as u128 => d as u64,
                _ => continue,
            };
            // move price between -10% and +30%
            let mv = (next() % 4001) as i128 - 1000; // -1000..+3000 per 10k
            let p1 = ((p0 as i128) * (10_000 + mv) / 10_000).max(1) as i64;
            let px1 = Px { price: p1, expo };
            let fee = (next() % 3001) as u16;
            let buyer = (next() % (10_001 - fee as u64)) as u16;
            let sp = split(dep, order, px1, fee, buyer).unwrap();
            assert_eq!(sp.to_seller as u128 + sp.to_buyer as u128 + sp.to_treasury as u128, dep as u128);
            if p1 >= p0 {
                assert!(yield_to_usd(sp.to_seller, px1).unwrap() >= order as u128);
            }
            // funding check agrees: deposit covers the price at entry
            assert!(yield_to_usd(dep, px0).unwrap() >= order as u128);
        }
    }
}

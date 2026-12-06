//! Exotic-collateral swap-calldata generation for the liquidator's generic exit
//! route.
//!
//! The deployed `AaveV3Liquidator.executeLiquidation` takes `(swapRouter,
//! swapCalldata)`: empty ⇒ the contract's built-in Uniswap V3 single-hop (plain
//! ERC-20 collateral); non-empty ⇒ approve the seized collateral to a vetted,
//! owner-allowlisted router and run pre-built calldata, so collateral with no
//! deep Uni V3 pool (sUSDe & other vault tokens) can be exited via Curve / a DEX
//! aggregator. This module builds that `(router, calldata)` from the **0x Swap
//! API** (v2, allowance-holder flow).
//!
//! It is opt-in and fails safe:
//!   * Only collateral listed in `EXOTIC_COLLATERAL` takes this path; everything
//!     else returns `None` ⇒ the caller uses the default Uni V3 route.
//!   * No `ZEROX_API_KEY`, no liquidity, or any error ⇒ `None` / `Err`, and the
//!     caller falls back to the default route.
//!   * On mainnet the live path gates every bundle on a Flashbots **zero-revert
//!     simulation before broadcast**, so an over-sized or stale quote simply
//!     fails the sim and the job is skipped — never lost gas or funds. The sell
//!     amount is therefore an oracle-priced *estimate* (bonus-adjusted, with a
//!     haircut so it never exceeds what the contract actually seizes), not exact.
//!
//! Operational prerequisites to actually fire (beyond the code here):
//!   1. `EXOTIC_COLLATERAL=<addr,addr>` — the collateral assets to route via 0x.
//!   2. `ZEROX_API_KEY=<key>` — a 0x Swap API key.
//!   3. The 0x AllowanceHolder router (the `transaction.to` 0x returns) must be
//!      allowlisted on the liquidator once via `setSwapRouter(router, true)`.

use alloy::primitives::{address, aliases::U24, Address, Bytes, U256};
use alloy::providers::{Provider, ProviderBuilder};
use anyhow::{anyhow, Result};
use std::collections::HashSet;
use tracing::{info, warn};

use crate::state::with_rpc_retry;

/// Uniswap V3 factory (mainnet) and the canonical fee tiers, used to auto-select
/// a tier whose pool actually exists for a given pair.
const UNI_V3_FACTORY: Address = address!("1F98431c8aD98523631AE4a59f267346ea31F984");
const UNI_V3_FEE_TIERS: [u32; 4] = [100, 500, 3000, 10000];

alloy::sol! {
    #[sol(rpc)]
    interface IUniV3Factory {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
    }
}
alloy::sol! {
    #[sol(rpc)]
    interface IUniV3Pool {
        function liquidity() external view returns (uint128);
    }
}

/// Pick the Uniswap V3 fee tier whose (token_in, token_out) pool has the deepest
/// in-range liquidity.
///
/// The liquidator's built-in swap route hardcodes a single tier via `swap_fee`;
/// if that tier has **no pool** (e.g. WETH/GHO 0.3%, which does not exist) the
/// in-contract swap call reverts with no reason and sinks the whole liquidation.
/// This queries the factory for every tier and returns the deepest-liquidity one.
/// Falls back to `preferred` if the reads fail or no tier has a pool (in which
/// case the swap would revert and the pre-flight/sim correctly skips it).
pub async fn pick_uniswap_v3_fee(
    rpc_url: &str,
    token_in: Address,
    token_out: Address,
    preferred: u32,
) -> u32 {
    let provider = match ProviderBuilder::new().connect(rpc_url).await {
        Ok(p) => p.erased(),
        Err(_) => return preferred,
    };
    let factory = IUniV3Factory::new(UNI_V3_FACTORY, &provider);
    let mut best: Option<(u32, u128)> = None;
    for fee in UNI_V3_FEE_TIERS {
        let fee24 = match U24::try_from(fee) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let f_ref = &factory;
        let pool = match with_rpc_retry("uniV3 getPool", || async move {
            f_ref.getPool(token_in, token_out, fee24).call().await
        })
        .await
        {
            Ok(p) => p,
            Err(_) => continue,
        };
        if pool == Address::ZERO {
            continue;
        }
        let pc = IUniV3Pool::new(pool, &provider);
        let pc_ref = &pc;
        // Read as string then parse, so this is agnostic to whether alloy maps
        // uint128 to a native or a Uint type.
        let liq: u128 = with_rpc_retry("uniV3 liquidity", || async move {
            pc_ref.liquidity().call().await
        })
        .await
        .map(|v| v.to_string().parse().unwrap_or(0u128))
        .unwrap_or(0u128);
        match best {
            Some((_, b)) if b >= liq => {}
            _ => best = Some((fee, liq)),
        }
    }
    match best {
        Some((fee, liq)) => {
            if fee != preferred {
                info!(
                    "uniV3 fee auto-select {token_in:#x}->{token_out:#x}: tier {fee} (liq={liq}); preferred {preferred} overridden"
                );
            }
            fee
        }
        None => {
            warn!(
                "uniV3: no pool for {token_in:#x}->{token_out:#x} at any tier; keeping {preferred} \
                 (built-in swap will revert — this pair needs the 0x/exotic route)"
            );
            preferred
        }
    }
}

alloy::sol! {
    #[sol(rpc)]
    interface IAaveOraclePx {
        function getAssetPrice(address asset) external view returns (uint256);
    }
}
alloy::sol! {
    #[sol(rpc)]
    interface IErc20Dec {
        function decimals() external view returns (uint8);
    }
}
alloy::sol! {
    #[sol(rpc)]
    interface IReserveConfig {
        function getReserveConfigurationData(address asset) external view returns (
            uint256 decimals,
            uint256 ltv,
            uint256 liquidationThreshold,
            uint256 liquidationBonus,
            uint256 reserveFactor,
            bool usageAsCollateralEnabled,
            bool borrowingEnabled,
            bool stableBorrowRateEnabled,
            bool isActive,
            bool isFrozen
        );
    }
}

/// Collateral assets (comma-separated 0x addresses in `EXOTIC_COLLATERAL`) that
/// must exit via the aggregator route instead of the contract's Uni V3 hop.
fn exotic_set() -> HashSet<Address> {
    std::env::var("EXOTIC_COLLATERAL")
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<Address>().ok())
        .collect()
}

/// True when this collateral is configured to exit via the aggregator route.
pub fn is_exotic(collateral: Address) -> bool {
    exotic_set().contains(&collateral)
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

/// Build `(router, calldata)` for an exotic collateral→debt swap via the 0x Swap
/// API, or `Ok(None)` to fall back to the contract's default Uni V3 route (when
/// the collateral is not flagged exotic, no key is set, or 0x reports no
/// liquidity).
pub async fn build_exotic_swap(
    rpc_url: &str,
    oracle: Address,
    chain_id: u64,
    collateral: Address,
    debt_asset: Address,
    debt_to_cover: U256,
    taker: Address,
) -> Result<Option<(Address, Bytes)>> {
    if !is_exotic(collateral) {
        return Ok(None);
    }
    let api_key = match std::env::var("ZEROX_API_KEY") {
        Ok(k) if !k.trim().is_empty() => k.trim().to_string(),
        _ => {
            warn!(
                "collateral {collateral:#x} is flagged EXOTIC but ZEROX_API_KEY is unset; \
                 falling back to the default Uni V3 route"
            );
            return Ok(None);
        }
    };

    // --- size the sell amount from oracle prices ------------------------------
    // seized ≈ debt_to_cover · debt_price · (1+bonus), expressed in collateral
    // units, minus a haircut so the encoded sellAmount never exceeds the
    // collateral the contract actually receives from liquidationCall.
    let provider = ProviderBuilder::new()
        .connect(rpc_url)
        .await
        .map_err(|e| anyhow!("swap: rpc connect: {e}"))?
        .erased();
    let ora = IAaveOraclePx::new(oracle, &provider);
    let erc_c = IErc20Dec::new(collateral, &provider);
    let erc_d = IErc20Dec::new(debt_asset, &provider);

    let ora_ref = &ora;
    let coll_price = with_rpc_retry("getAssetPrice(collateral)", || async move {
        ora_ref.getAssetPrice(collateral).call().await
    })
    .await
    .map_err(|e| anyhow!("swap: collateral price: {e}"))?;
    let ora_ref = &ora;
    let debt_price = with_rpc_retry("getAssetPrice(debt)", || async move {
        ora_ref.getAssetPrice(debt_asset).call().await
    })
    .await
    .map_err(|e| anyhow!("swap: debt price: {e}"))?;
    let erc_c_ref = &erc_c;
    let coll_dec = with_rpc_retry("decimals(collateral)", || async move {
        erc_c_ref.decimals().call().await
    })
    .await
    .map_err(|e| anyhow!("swap: collateral decimals: {e}"))?;
    let erc_d_ref = &erc_d;
    let debt_dec = with_rpc_retry("decimals(debt)", || async move {
        erc_d_ref.decimals().call().await
    })
    .await
    .map_err(|e| anyhow!("swap: debt decimals: {e}"))?;

    if coll_price.is_zero() || debt_price.is_zero() {
        return Err(anyhow!(
            "swap: zero oracle price (coll={coll_price} debt={debt_price})"
        ));
    }

    // Prefer Aave's real on-chain liquidation bonus for this collateral. The
    // sell-amount must not exceed the collateral `liquidationCall` actually
    // seizes; a flat guess that is too high makes the 0x quote oversell, so the
    // Flashbots zero-revert sim reverts and the win is skipped. liquidationBonus
    // is 1e4-based (e.g. 10750 = +7.5%); the premium in bps is value-10000.
    // Falls back to EXOTIC_LIQ_BONUS_BPS only when the read fails or is unusable.
    let dp = IReserveConfig::new(*crate::keeper::AAVE_PROTOCOL_DATA_PROVIDER, &provider);
    let dp_ref = &dp;
    let bonus_bps = match with_rpc_retry("getReserveConfigurationData", || async move {
        dp_ref.getReserveConfigurationData(collateral).call().await
    })
    .await
    {
        Ok(cfg) => cfg
            .liquidationBonus
            .to_string()
            .parse::<u64>()
            .ok()
            .and_then(|lb| lb.checked_sub(10_000))
            .filter(|p| *p > 0)
            .unwrap_or_else(|| {
                warn!("exotic: on-chain liquidationBonus unusable for {collateral:#x}; using EXOTIC_LIQ_BONUS_BPS");
                env_u64("EXOTIC_LIQ_BONUS_BPS", 500)
            }),
        Err(e) => {
            warn!("exotic: liquidationBonus read failed ({e}); using EXOTIC_LIQ_BONUS_BPS");
            env_u64("EXOTIC_LIQ_BONUS_BPS", 500)
        }
    };
    info!("exotic: liquidation bonus for {collateral:#x} = {bonus_bps} bps (sell sizing)");
    let haircut_bps = env_u64("EXOTIC_SIZE_HAIRCUT_BPS", 200).min(9_000);
    let slippage_bps = env_u64("EXOTIC_SLIPPAGE_BPS", 100);

    // sell = debt_to_cover · debt_price · 10^coll_dec · (10000+bonus) · (10000-haircut)
    //        / (10^debt_dec · coll_price · 10000 · 10000)
    let ten = U256::from(10u64);
    let coll_scale = ten.pow(U256::from(coll_dec as u64));
    let debt_scale = ten.pow(U256::from(debt_dec as u64));
    let num = debt_to_cover
        .checked_mul(debt_price)
        .and_then(|x| x.checked_mul(coll_scale))
        .and_then(|x| x.checked_mul(U256::from(10_000 + bonus_bps)))
        .and_then(|x| x.checked_mul(U256::from(10_000u64.saturating_sub(haircut_bps))))
        .ok_or_else(|| anyhow!("swap: sell-amount overflow"))?;
    let den = debt_scale
        .checked_mul(coll_price)
        .and_then(|x| x.checked_mul(U256::from(100_000_000u64)))
        .ok_or_else(|| anyhow!("swap: sell-amount denom overflow"))?;
    let sell_amount = num / den;
    if sell_amount.is_zero() {
        return Err(anyhow!("swap: computed zero sell amount"));
    }

    // --- 0x Swap API v2 (allowance-holder) quote ------------------------------
    let base = std::env::var("ZEROX_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://api.0x.org".to_string());
    // Build the query string inline (all values are URL-safe: hex addresses +
    // decimal integers), avoiding reqwest's optional `query` helper.
    let url = format!(
        "{base}/swap/allowance-holder/quote\
         ?chainId={chain_id}\
         &sellToken={collateral:#x}\
         &buyToken={debt_asset:#x}\
         &sellAmount={sell_amount}\
         &taker={taker:#x}\
         &slippageBps={slippage_bps}"
    );
    let client = reqwest::Client::builder().use_rustls_tls().build()?;
    let resp = client
        .get(&url)
        .header("0x-api-key", api_key)
        .header("0x-version", "v2")
        .header("accept", "application/json")
        .timeout(std::time::Duration::from_secs(6))
        .send()
        .await
        .map_err(|e| anyhow!("swap: 0x request: {e}"))?
        .error_for_status()
        .map_err(|e| anyhow!("swap: 0x http: {e}"))?
        .json::<serde_json::Value>()
        .await
        .map_err(|e| anyhow!("swap: 0x json: {e}"))?;

    if resp.get("liquidityAvailable").and_then(|v| v.as_bool()) == Some(false) {
        warn!("0x reports no liquidity for {collateral:#x}->{debt_asset:#x}; skipping exotic swap");
        return Ok(None);
    }
    let tx = resp
        .get("transaction")
        .ok_or_else(|| anyhow!("swap: 0x response missing transaction"))?;
    let router: Address = tx
        .get("to")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("swap: 0x transaction.to missing"))?
        .parse()
        .map_err(|e| anyhow!("swap: bad router addr: {e}"))?;
    let calldata: Bytes = tx
        .get("data")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("swap: 0x transaction.data missing"))?
        .parse()
        .map_err(|e| anyhow!("swap: bad calldata: {e}"))?;

    info!(
        "exotic swap via 0x: {collateral:#x}->{debt_asset:#x} sell≈{sell_amount} \
         router={router:#x} calldata={}B (router must be allowlisted via setSwapRouter)",
        calldata.len()
    );
    Ok(Some((router, calldata)))
}

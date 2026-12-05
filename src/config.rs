//! Runtime configuration loaded from `.env` and environment variables.

use alloy::primitives::Address;
use anyhow::Result;
use std::env;
use std::path::PathBuf;
use tracing::warn;

#[derive(Clone, Debug)]
pub struct Settings {
    pub ws_rpc: String,
    pub ipc_rpc: Option<String>,
    pub state_rpc: String,
    /// State endpoint for the mempool SCANNER's revm simulations and fork-head
    /// poll only. Split from `state_rpc` so the scanner's high-volume,
    /// speculative state reads do not compete with (and rate-limit) the keeper's
    /// resolution and the execute path, which must stay reliable. Defaults to a
    /// free public endpoint, leaving `state_rpc`/HTTP_RPC entirely for the keeper.
    pub scanner_state_rpc: String,
    pub anvil_rpc: Option<String>,
    pub log_path: PathBuf,
    pub max_lag: u64,
    pub depth: u64,
    pub poll_seconds: f64,
    pub worker_concurrency: usize,
    /// Concurrent revm simulations. Deliberately far below
    /// `worker_concurrency`: each simulation fans out into many
    /// eth_getStorageAt / eth_getBalance calls, so 8 at once is what
    /// triggers provider rate limits (-32005).
    pub sim_concurrency: usize,
    /// Concurrent tx-body fetches (`eth_getTransactionByHash`).
    ///
    /// This permit is taken with `try_acquire_owned`, so when it is exhausted
    /// the transaction is DROPPED rather than queued. Lowering it cuts RPC
    /// pressure but observes fewer mempool transactions -- that is deliberate
    /// backpressure for a read-only observer, not a silent failure.
    pub fetch_concurrency: usize,
    pub sim_timeout_ms: u64,
}

impl Settings {
    pub fn from_env() -> Result<Self> {
        let _ = dotenvy::dotenv();

        let mut ws_rpc = read_trimmed("WS_RPC");
        let ipc_rpc = non_empty(read_trimmed("IPC_RPC"));
        let http_rpc = non_empty(read_trimmed("HTTP_RPC"));
        let anvil_rpc = non_empty(read_trimmed("ANVIL_RPC"));
        let prefer_anvil = matches!(
            read_trimmed("PREFER_ANVIL").to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        );

        if ws_rpc.is_empty() && ipc_rpc.is_none() {
            warn!("WS_RPC and IPC_RPC unset; defaulting to wss://ethereum-rpc.publicnode.com");
            ws_rpc = "wss://ethereum-rpc.publicnode.com".to_string();
        }

        let derived_http = ws_to_http(&ws_rpc);

        // In-process Revm queries state directly from HTTP_RPC (lag = 0 against upstream)
        // when available, falling back to WS-derived HTTPS before local ANVIL_RPC.
        let state_rpc = if prefer_anvil {
            anvil_rpc
                .clone()
                .or_else(|| http_rpc.clone())
                .or(derived_http)
                .unwrap_or_else(|| "https://ethereum-rpc.publicnode.com".to_string())
        } else {
            http_rpc
                .clone()
                .or(derived_http)
                .or_else(|| anvil_rpc.clone())
                .unwrap_or_else(|| "https://ethereum-rpc.publicnode.com".to_string())
        };

        // Split the scanner's state load off state_rpc. Defaults to publicnode so
        // the keeper/execute endpoint (HTTP_RPC) is not saturated by the scanner's
        // per-pending-tx simulations and 3s fork-head poll — the exact load that
        // was exhausting a low-CUPS Alchemy tier. Set SCANNER_STATE_RPC to a
        // dedicated second endpoint (e.g. a separate Alchemy app) for reliability.
        let scanner_state_rpc = non_empty(read_trimmed("SCANNER_STATE_RPC")).unwrap_or_else(|| {
            warn!(
                "SCANNER_STATE_RPC unset; scanner simulations + fork-head poll default to \
                 publicnode so HTTP_RPC stays free for the keeper/execute path. Set \
                 SCANNER_STATE_RPC to a dedicated endpoint for reliable mempool simulation."
            );
            "https://ethereum-rpc.publicnode.com".to_string()
        });

        let log_raw = non_empty(read_trimmed("LOG_PATH"))
            .or_else(|| non_empty(read_trimmed("MEMPOLSCAN_LOG_PATH")))
            .unwrap_or_else(|| "logs/hits.jsonl".to_string());

        Ok(Self {
            ws_rpc,
            ipc_rpc,
            state_rpc,
            scanner_state_rpc,
            anvil_rpc,
            log_path: PathBuf::from(log_raw),
            max_lag: read_u64("FORK_MAX_LAG", 3, 0),
            depth: read_u64("FORK_CHECK_DEPTH", 1, 0),
            poll_seconds: read_f64("FORK_POLL_SECONDS", 3.0, 0.5),
            worker_concurrency: read_u64("WORKER_CONCURRENCY", 8, 1) as usize,
            sim_concurrency: read_u64("SIM_CONCURRENCY", 2, 1) as usize,
            fetch_concurrency: read_u64("FETCH_CONCURRENCY", 8, 1) as usize,
            // 10s, up from 6s: with_rpc_retry can add up to 3.5s of backoff
            // (500ms + 1s + 2s) to a single state read under rate limiting, so a
            // 6s budget was being spent on backoff rather than on execution.
            sim_timeout_ms: read_u64("SIM_TIMEOUT_MS", 10_000, 500),
        })
    }
}

fn read_trimmed(name: &str) -> String {
    let raw = env::var(name).unwrap_or_default();
    let trimmed = raw.trim();
    let unquoted = if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    unquoted.trim().to_string()
}

fn ws_to_http(ws: &str) -> Option<String> {
    if let Some(rest) = ws.strip_prefix("wss://") {
        Some(format!("https://{rest}"))
    } else {
        ws.strip_prefix("ws://")
            .map(|rest| format!("http://{rest}"))
    }
}

/// Resolve a chain-specific contract address from `name` in the environment,
/// falling back to `default` (the Ethereum-mainnet value) when unset or
/// unparseable. This is what makes the keeper multi-chain: an L2 lane sets
/// `AAVE_POOL` / `AAVE_ORACLE` / `AAVE_DATA_PROVIDER` / `WRAPPED_NATIVE` for its
/// chain; mainnet leaves them unset and gets the baked-in defaults unchanged.
pub fn env_addr(name: &str, default: Address) -> Address {
    let raw = read_trimmed(name);
    if raw.is_empty() {
        return default;
    }
    match raw.parse::<Address>() {
        Ok(a) => a,
        Err(_) => {
            warn!("Ignoring invalid {name}={raw:?}; using default {default:#x}");
            default
        }
    }
}

fn non_empty(val: String) -> Option<String> {
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

fn read_u64(name: &str, default: u64, minimum: u64) -> u64 {
    let raw = read_trimmed(name);
    if raw.is_empty() {
        return default;
    }
    match raw.parse::<u64>() {
        Ok(v) => v.max(minimum),
        Err(_) => {
            warn!("Ignoring invalid {name}={raw:?}; using {default}");
            default
        }
    }
}

fn read_f64(name: &str, default: f64, minimum: f64) -> f64 {
    let raw = read_trimmed(name);
    if raw.is_empty() {
        return default;
    }
    match raw.parse::<f64>() {
        Ok(v) if v.is_finite() => v.max(minimum),
        _ => {
            warn!("Ignoring invalid {name}={raw:?}; using {default:.1}");
            default
        }
    }
}

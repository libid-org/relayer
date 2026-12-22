//! The relayer's TOML file: one chain's [`Config`], its node and key, its state and how
//! it serves. `RELAYER_RPC_URL`, `RELAYER_SIMULATE_URLS`, `RELAYER_SIGNER` and `RELAYER_PORT`
//! override the file; relative paths are read from the file's directory.

use std::{
    path::{
        Path,
        PathBuf,
    },
    time::Duration,
};

use alloy::primitives::{
    Address,
    U256,
};
use libid_limits::WindowLimits;
use serde::{
    Deserialize,
    Deserializer,
};

use crate::{
    config::{
        Config,
        FeeParams,
        L1Fee,
        SimulateBy,
        FEE_PERCENT,
        LOSS_HOLD,
        PER_IP_GAS,
        PER_NODE_GAS,
        QUEUE_WAIT,
        REPAY_GAS_LIMIT,
        SESSION_GAS_LIMIT,
        TICK_TIMEOUT,
    },
    http::Limits,
    relay::Error,
};

/// How old the simulation fork in use may get before it is refreshed.
const SIMULATE_MAX_AGE: Duration = Duration::from_secs(5);

/// A loaded file, with the environment's overrides. Holds the signer spec, so it has
/// no `Debug`.
pub struct Settings {
    /// The chain configuration.
    pub config: Config,
    /// The node's JSON-RPC endpoint.
    pub rpc_url: Option<String>,
    /// Two anvil forks of the node that serve its `eth_simulateV1`, and the age at
    /// which the one in use is refreshed.
    pub simulate: Option<([String; 2], Duration)>,
    /// The key, for `libid-signer`: a hex key or an AWS KMS key id.
    pub signer: Option<String>,
    /// The SQLite ledger.
    pub db: PathBuf,
    /// The API's port, on every IPv4 interface.
    pub port: u16,
    /// The port of `/metrics`, on every IPv4 interface.
    pub metrics_port: u16,
    /// What bounds the API's requests.
    pub limits: Limits,
    /// How often the relayer ticks.
    pub poll_interval: Duration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    chain: Chain,
    contracts: Contracts,
    key: Key,
    fees: Fees,
    state: State,
    http: Http,
    limits: Limit,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Chain {
    rpc_url: Option<String>,
    simulate_urls: Option<Vec<String>>,
    #[serde(default, with = "humantime_serde")]
    simulate_max_age: Option<Duration>,
    #[serde(default)]
    simulate_by: SimulateBy,
    chain_id: u64,
    network_file: Option<PathBuf>,
    #[serde(with = "humantime_serde")]
    block_time: Duration,
    #[serde(with = "humantime_serde")]
    poll_interval: Duration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Contracts {
    factory: Address,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Key {
    signer: Option<String>,
    address: Address,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fees {
    #[serde(with = "humantime_serde")]
    inclusion_window: Duration,
    #[serde(with = "humantime_serde")]
    quote_validity: Duration,
    #[serde(default = "queue_wait", with = "humantime_serde")]
    queue_wait: Duration,
    tip_percentile: f64,
    l1_fee: L1Fee,
    l1_margin_percent: u64,
    max_fee_percent: u64,
    max_cancel_fee_percent: u64,
    fee_params: FeeParams,
    #[serde(default = "fee_percent")]
    fee_percent: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    db: PathBuf,
    #[serde(default = "tick_timeout", with = "humantime_serde")]
    tick_timeout: Duration,
}

fn tick_timeout() -> Duration {
    TICK_TIMEOUT
}

fn queue_wait() -> Duration {
    QUEUE_WAIT
}

fn loss_hold() -> Duration {
    LOSS_HOLD
}

fn fee_percent() -> u64 {
    FEE_PERCENT
}

fn session_gas_limit() -> u64 {
    SESSION_GAS_LIMIT
}

fn repay_gas_limit() -> u64 {
    REPAY_GAS_LIMIT
}

fn per_node_gas() -> WindowLimits {
    PER_NODE_GAS.parse().expect("a window spec")
}

/// A `<count>/<window>` spec.
fn windows<'de, D: Deserializer<'de>>(d: D) -> Result<WindowLimits, D::Error> {
    String::deserialize(d)?
        .parse()
        .map_err(serde::de::Error::custom)
}

/// An optional `<count>/<window>` spec.
fn some_windows<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<WindowLimits>, D::Error> {
    windows(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Http {
    port: u16,
    metrics_port: u16,
    #[serde(with = "humantime_serde")]
    request_timeout: Duration,
    concurrency_limit: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limit {
    #[serde(default = "per_node_gas", deserialize_with = "windows")]
    per_node_gas: WindowLimits,
    #[serde(default)]
    per_ip: bool,
    #[serde(default, deserialize_with = "some_windows")]
    per_ip_gas: Option<WindowLimits>,
    #[serde(default = "loss_hold", with = "humantime_serde")]
    loss_hold: Duration,
    #[serde(default = "session_gas_limit")]
    session_gas_limit: u64,
    #[serde(default = "repay_gas_limit")]
    repay_gas_limit: u64,
    sponsor_onboarding: Option<bool>,
    max_gas_limit: u64,
    #[serde(default)]
    max_value: Option<U256>,
    supported_releases: Vec<u64>,
    node_error_ticks: u32,
    receipt_lag_blocks: u64,
    min_balance: U256,
}

/// The fields of a chain-configurations `networks/*.toml` the relayer reads.
#[derive(Deserialize)]
struct Network {
    network: NetworkId,
}

#[derive(Deserialize)]
struct NetworkId {
    chain_id: u64,
}

impl Settings {
    /// The file at `path`, with the overrides `env` names. A file that cannot be read
    /// is its `std::io::Error`.
    pub fn load(
        path: &Path,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, Error> {
        let base = path.parent().unwrap_or(Path::new("."));
        let File {
            chain,
            contracts,
            key,
            fees,
            state,
            http,
            limits,
        } = parse(path)?;
        if let Some(file) = &chain.network_file {
            let named = |e| format!("network_file {}: {e}", file.display());
            let Network { network } = parse(&base.join(file)).map_err(named)?;
            let (theirs, ours) = (network.chain_id, chain.chain_id);
            if theirs != ours {
                let file = file.display();
                let both =
                    format!("{file} has chain_id {theirs}, [chain] chain_id {ours}");
                return Err(format!("{both}: name the same chain").into());
            }
        }
        let (port, named) = match env("RELAYER_PORT") {
            Some(port) => (
                port.parse().map_err(|e| format!("RELAYER_PORT: {e}"))?,
                "RELAYER_PORT",
            ),
            None => (http.port, "[http] port"),
        };
        if port != 0 && port == http.metrics_port {
            let same = format!("{named} {port} is [http] metrics_port");
            return Err(format!("{same}: give each its own port").into());
        }
        let zero = [
            (chain.poll_interval.is_zero(), "[chain] poll_interval"),
            (http.request_timeout.is_zero(), "[http] request_timeout"),
            (state.tick_timeout.is_zero(), "[state] tick_timeout"),
            (http.concurrency_limit == 0, "[http] concurrency_limit"),
            (limits.session_gas_limit == 0, "[limits] session_gas_limit"),
            (limits.repay_gas_limit == 0, "[limits] repay_gas_limit"),
        ];
        if let Some((_, name)) = zero.iter().find(|(zero, _)| *zero) {
            return Err(format!("{name} is 0: set it above 0").into());
        }
        if limits.per_ip_gas.is_some() && !limits.per_ip {
            return Err(
                "[limits] per_ip_gas is set while per_ip is off: set per_ip = true, \
                        or drop per_ip_gas"
                    .into(),
            );
        }
        let per_ip = limits.per_ip.then(|| {
            let default = || PER_IP_GAS.parse().expect("a window spec");
            limits.per_ip_gas.unwrap_or_else(default)
        });
        let rpc_url = env("RELAYER_RPC_URL");
        if rpc_url.as_deref() == Some("") {
            return Err(
                "RELAYER_RPC_URL is empty: set it, or unset it for [chain] rpc_url"
                    .into(),
            );
        }
        if chain.rpc_url.as_deref() == Some("") {
            return Err(
                "[chain] rpc_url is empty: set it, or drop it for RELAYER_RPC_URL".into(),
            );
        }
        let simulate_urls = match env("RELAYER_SIMULATE_URLS") {
            Some(urls) => Some(urls.split(',').map(|u| u.trim().to_owned()).collect()),
            None => chain.simulate_urls,
        };
        let simulate = match simulate_urls {
            None => None,
            Some(urls) => match <[String; 2]>::try_from(urls) {
                Ok(urls) if urls.iter().all(|u| !u.is_empty()) => {
                    let max_age = chain.simulate_max_age.unwrap_or(SIMULATE_MAX_AGE);
                    if max_age.is_zero() {
                        return Err("[chain] simulate_max_age is 0".into());
                    }
                    Some((urls, max_age))
                }
                _ => {
                    return Err("simulate_urls takes two fork URLs, neither empty: set \
                                [chain] simulate_urls or RELAYER_SIMULATE_URLS"
                        .into());
                }
            },
        };
        if simulate.is_some() && chain.simulate_by == SimulateBy::EthCall {
            return Err("[chain] simulate_by \"eth_call\" uses no fork: drop it or \
                        simulate_urls"
                .into());
        }
        let signer = env("RELAYER_SIGNER");
        if signer.as_deref() == Some("") {
            return Err(
                "RELAYER_SIGNER is empty: set it, or unset it for [key] signer".into(),
            );
        }
        if key.signer.as_deref() == Some("") {
            return Err(
                "[key] signer is empty: set it, or drop it for RELAYER_SIGNER".into(),
            );
        }
        let config = Config {
            chain_id: chain.chain_id,
            simulate_by: chain.simulate_by,
            factory: contracts.factory,
            supported_releases: limits.supported_releases,
            max_gas_limit: limits.max_gas_limit,
            max_value: limits.max_value,
            relayer: key.address,
            l1_fee: fees.l1_fee,
            l1_margin: fees.l1_margin_percent,
            inclusion_window: fees.inclusion_window,
            quote_validity: fees.quote_validity,
            queue_wait: fees.queue_wait,
            block_time: chain.block_time,
            fee_params: fees.fee_params,
            tip_percentile: fees.tip_percentile,
            max_fee_percent: fees.max_fee_percent,
            max_cancel_fee_percent: fees.max_cancel_fee_percent,
            min_balance: limits.min_balance,
            node_error_ticks: limits.node_error_ticks,
            receipt_lag_blocks: limits.receipt_lag_blocks,
            fee_percent: fees.fee_percent,
            per_node: limits.per_node_gas,
            per_ip,
            loss_hold: limits.loss_hold,
            session_gas_limit: limits.session_gas_limit,
            repay_gas_limit: limits.repay_gas_limit,
            sponsor_onboarding: limits.sponsor_onboarding.unwrap_or(chain.chain_id != 1),
            tick_timeout: state.tick_timeout,
        };
        config.validate()?;
        Ok(Self {
            config,
            rpc_url: rpc_url.or(chain.rpc_url),
            simulate,
            signer: signer.or(key.signer),
            db: base.join(state.db),
            port,
            metrics_port: http.metrics_port,
            limits: Limits {
                timeout: http.request_timeout,
                concurrency: http.concurrency_limit,
            },
            poll_interval: chain.poll_interval,
        })
    }
}

/// The TOML file at `path`; an error is placed by line and column without the source
/// line toml quotes, which may hold a key, and a file that cannot be read is its
/// `std::io::Error`.
fn parse<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Error> {
    let text = std::fs::read_to_string(path)?;
    toml::from_str(&text).map_err(|e| {
        let at = e.span().map_or(String::new(), |span| {
            let before = &text[..span.start];
            let column = before
                .rsplit('\n')
                .next()
                .unwrap_or_default()
                .chars()
                .count();
            let line = before.matches('\n').count() + 1;
            format!("line {line}, column {}: ", column + 1)
        });
        format!("{at}{}", e.message()).into()
    })
}

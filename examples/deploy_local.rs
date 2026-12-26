//! The wallet stack on a fresh anvil, and a relayer file for it: compose.yaml's
//! one-shot `deploy`. Dev only: the stack's verifiers, GitHub's at a fee, X's and
//! Telegram's at none, are stubs that check no proof. Beside the file, `stack.json`
//! names the stack's wallet registry, identity registry and escrow, which a page reads
//! and the relayer does not.
//!
//! Run again with the file's factory deployed, it leaves both be; on an anvil that is
//! neither fresh nor deployed by it, it refuses.

use std::path::PathBuf;

use alloy::{
    primitives::U256,
    providers::{
        Provider,
        ProviderBuilder,
    },
    signers::local::PrivateKeySigner,
};
use clap::Parser;
use relayer::{
    relay::Error,
    settings::Settings,
};
use stack_contracts::{
    bindings::ceremony::CeremonyProofVerifier,
    platform_verifier::PlatformVerifier,
    testing::{
        deploy_stub_platform_verifier,
        deploy_wallet_stack,
    },
    Artifacts,
};

/// What GitHub's stub charges for a login, in wei.
const GITHUB_FEE: u64 = 1_000_000_000_000;

#[derive(Parser)]
struct Args {
    /// The anvil the relayer reaches, written into the file.
    #[arg(long, env = "RELAYER_RPC_URL", default_value = "http://127.0.0.1:8545")]
    rpc_url: String,
    /// The deployer's hex key, the stack's owner. The relayer is anvil's account 1.
    #[arg(long, env = "DEPLOYER_KEY", hide_env_values = true)]
    deployer: PrivateKeySigner,
    /// The relayer file to write.
    #[arg(long, env = "RELAYER_CONFIG", default_value = "relayer.toml")]
    out: PathBuf,
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let Args {
        rpc_url,
        deployer,
        out,
    } = Args::parse();
    let owner = deployer.address();
    let provider = ProviderBuilder::new()
        .wallet(deployer)
        .connect_http(rpc_url.parse()?);
    // Receipts every 100 ms: alloy polls a host it does not take for local every 7 s.
    provider
        .client()
        .set_poll_interval(std::time::Duration::from_millis(100));
    if out.exists() {
        let factory = Settings::load(&out, |_| None)?.config.factory;
        if !provider.get_code_at(factory).await?.is_empty() {
            println!(
                "{} names deployed factory {factory}: left as is",
                out.display()
            );
            return Ok(());
        }
    }
    if provider.get_transaction_count(owner).await? != 0 {
        return Err("the deployer has sent before: start a fresh anvil".into());
    }
    let artifacts = Artifacts::embedded();
    let stack = deploy_wallet_stack(&provider, &artifacts, owner).await?;
    let verifiers = CeremonyProofVerifier::new(stack.proof_verifier, &provider);
    for (platform, fee) in [
        (PlatformVerifier::GitHub, GITHUB_FEE),
        (PlatformVerifier::Telegram, 0),
    ] {
        let (id, fee) = (platform.platform_id(), U256::from(fee));
        let stub =
            deploy_stub_platform_verifier(&provider, &artifacts, id, fee, None).await?;
        let set = verifiers.setVerifier(id, 1, stub).send().await?;
        if !set.get_receipt().await?.status() {
            return Err("CeremonyProofVerifier.setVerifier reverted".into());
        }
    }
    let relayer = provider.get_accounts().await?[1];
    let file = include_str!("deploy_local.toml")
        .replace("{rpc_url}", &rpc_url)
        .replace("{chain_id}", &provider.get_chain_id().await?.to_string())
        .replace("{factory}", &stack.factory.to_string())
        .replace("{relayer}", &relayer.to_string())
        .replace("{release}", &stack.release.version.to_string());
    std::fs::write(&out, file)?;
    Settings::load(&out, |_| None)?;
    let addresses = serde_json::json!({
        "registry": stack.wallet_registry,
        "identityRegistry": stack.identities,
        "escrow": stack.escrow,
    });
    std::fs::write(out.with_file_name("stack.json"), addresses.to_string())?;
    println!("wrote {}: factory {}", out.display(), stack.factory);
    Ok(())
}

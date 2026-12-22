//! `[chain] simulate_by = "eth_call"`: calls run and measured by one `eth_call`, for a
//! node without `eth_simulateV1`. A state override places `measure.yul`'s contract at
//! the relayer's own address, so a call has the caller and origin of a send. It gives
//! each call's status, return data and peak gas, not its gas after the refund
//! (EIP-3529), and a refund to the relayer costs 19 gas more, its code's.

use alloy::{
    eips::BlockId,
    primitives::{
        hex,
        Address,
        Bytes,
        U256,
    },
    providers::Provider,
    rpc::types::{
        simulate::SimCallResult,
        state::{
            AccountOverride,
            StateOverride,
        },
        BlockOverrides,
        TransactionRequest,
    },
};

use crate::{
    check::{
        node,
        Refusal,
    },
    gas,
};

/// `measure.yul`'s runtime code.
const CODE: &[u8] = &hex!(
    "3615608d575f355f1a605557425f52602060015b368110601d57505ff35b906060906020"
     "833591600181538260400182860160018301375f80604185018382305af1503d81523d5f"
     "8383013e3d01019201016013565b60213560401936018147106089575f81819260418337"
     "815a946001355af1905a9003905f526020523d5f60403e3d6040015ffd5b5f80fd5b00"
);

/// What the contract measures of a call that runs nothing: the call of a cold account,
/// and its own seven opcodes around it.
const CALL: u64 = 2_616;

/// A value transfer's gas, less the stipend it returns unused.
const TRANSFER: u64 = 9_000 - 2_300;

const INTRINSIC: u64 = 21_000;

/// `txs`, each run alone after `block`, latest or older, at `time`, called by
/// `relayer`. Its gas used and its peak are both the peak.
pub async fn measure<P: Provider>(
    provider: &P,
    relayer: Address,
    txs: &[TransactionRequest],
    time: u64,
    block: BlockId,
) -> Result<Vec<SimCallResult>, Refusal> {
    let mut input = vec![0];
    for tx in txs {
        let data = tx.input.input().cloned().unwrap_or_default();
        let to = tx.to.and_then(|to| to.to().copied()).unwrap_or_default();
        input.extend(U256::from(data.len()).to_be_bytes::<32>());
        input.extend(to.into_word());
        input.extend(tx.value.unwrap_or_default().to_be_bytes::<32>());
        input.extend(data);
    }
    let call = TransactionRequest::default()
        .from(relayer)
        .to(relayer)
        .input(Bytes::from(input).into());
    let code = AccountOverride {
        code: Some(CODE.into()),
        ..Default::default()
    };
    let at = BlockOverrides {
        time: Some(time),
        ..Default::default()
    };
    let output = provider
        .call(call)
        .block(block)
        .overrides(StateOverride::from_iter([(relayer, code)]))
        .with_block_overrides(at)
        .await
        .map_err(node)?;
    let mut output = &output[..];
    match word(&mut output) {
        None => return Err(node("the node's eth_call ignored a code override")),
        Some(ran) if ran != U256::from(time) => {
            return Err(node("the node's eth_call ignored a time override"));
        }
        Some(_) => {}
    }
    let runs = txs.iter().map(|tx| run(tx, &mut output));
    runs.collect::<Option<Vec<_>>>().ok_or_else(|| {
        node("the node's eth_call ran out of gas, or the relayer's balance is under the value")
    })
}

/// `tx`'s result, off the front of `output`; `None` when the call was not made.
fn run(tx: &TransactionRequest, output: &mut &[u8]) -> Option<SimCallResult> {
    let len = usize::try_from(word(output)?).ok()?;
    let mut result = output.split_off(..len)?;
    let (status, measured) = (word(&mut result)?, word(&mut result)?);
    let data = tx.input.input().map(|i| &i[..]).unwrap_or_default();
    let transfer = match tx.value.unwrap_or_default().is_zero() {
        true => 0,
        false => TRANSFER,
    };
    let ran = u64::try_from(measured)
        .ok()?
        .saturating_sub(CALL + transfer);
    let used = (INTRINSIC + gas::calldata_gas(data) + ran).max(gas::floor(data));
    Some(SimCallResult {
        return_data: Bytes::copy_from_slice(result),
        logs: vec![],
        gas_used: used,
        max_used_gas: Some(used),
        status: !status.is_zero(),
        error: None,
    })
}

/// The word at the front of `bytes`, taken off.
fn word(bytes: &mut &[u8]) -> Option<U256> {
    bytes.split_off(..32).map(U256::from_be_slice)
}

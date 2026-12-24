//! What a node's error text says about a transaction it refused.

use crate::check::answered;

/// Words of a pool's refusal that the same send meets again: fees, gas, funds, or a
/// transaction over the node's size.
const FOR_GOOD: [&str; 4] = ["fee", "gas", "funds", "oversized"];

/// Words of a pool's refusal that may pass: a replacement, an underpriced send, or one
/// too cheap to compete in a full pool.
const FOR_NOW: [&str; 3] = ["replacement", "underpriced", "compete"];

/// The lowercase words of `message`, a camelCase one split at each capital.
pub(crate) fn words(message: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(message.len());
    let mut lower = false;
    for c in message.chars() {
        if lower && c.is_ascii_uppercase() {
            spaced.push(' ');
        }
        lower = c.is_ascii_lowercase();
        spaced.push(c);
    }
    let words = spaced.split(|c: char| !c.is_ascii_alphanumeric());
    words
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// A node's answer that names a refusal of its pool, in whole words: [`FOR_GOOD`],
/// [`FOR_NOW`], "under priced" (`UnderPriced`), or a pool that "is full". Not "nonce
/// too low", which a gateway that sends again answers for a send it landed, nor a rate
/// limit.
pub(crate) fn pool_refused(message: &str) -> bool {
    let words = words(message);
    let named = |w: &String| FOR_GOOD.contains(&&w[..]) || FOR_NOW.contains(&&w[..]);
    let pair = |w: &[String]| w == ["is", "full"] || w == ["under", "priced"];
    words.iter().any(named) || words.windows(2).any(pair)
}

/// A node error that the same run or send meets again: an error response naming
/// [`FOR_GOOD`] in whole words and no [`FOR_NOW`] one.
pub(crate) fn deterministic(e: &str) -> bool {
    let Some(message) = answered(e) else {
        return false;
    };
    let words = words(message);
    let named = |list: &[&str]| words.iter().any(|w| list.contains(&&w[..]));
    named(&FOR_GOOD) && !named(&FOR_NOW)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::{
        refusal,
        Refusal,
    };

    #[test]
    fn only_a_node_answer_naming_fees_gas_or_funds_is_deterministic() {
        use alloy::{
            rpc::json_rpc::ErrorPayload,
            transports::{
                RpcError,
                TransportErrorKind,
            },
        };
        let answer = |message: &str| {
            RpcError::ErrorResp(ErrorPayload {
                code: -32000,
                message: message.to_owned().into(),
                data: None,
            })
        };
        let url = "error sending request for url (https://gas.example/funds?fee=1)";
        let cases = [
            (answer("insufficient funds for gas * price + value"), true),
            (answer("header not found"), false),
            (answer("oversized data"), true),
            (answer("FeeTooLow"), true),
            (answer("FeeTooLowToCompete"), false),
            (TransportErrorKind::custom_str(url), false),
        ];
        for (e, expected) in cases {
            let Refusal::Node(text) = refusal(e) else {
                panic!()
            };
            assert_eq!(deterministic(&text), expected, "{text}");
        }
    }

    #[test]
    fn only_a_pool_refusal_in_whole_words_uncommits_a_send() {
        let cases = [
            ("replacement transaction underpriced", true),
            ("txpool is full", true),
            ("insufficient funds for gas * price + value", true),
            ("oversized data", true),
            ("InsufficientFunds", true),
            ("FeeTooLow", true),
            ("FeeTooLowToCompete", true),
            ("ReplacementTransactionUnderpriced", true),
            ("UnderPriced", true),
            ("nonce too low", false),
            ("NonceTooLow", false),
            ("already known", false),
            ("rate limit exceeded", false),
            ("bad gateway (ray id 8feeb2c1)", false),
        ];
        for (message, refused) in cases {
            assert_eq!(pool_refused(message), refused, "{message}");
        }
    }

    #[test]
    fn camel_case_splits_into_words() {
        let cases = [
            ("InsufficientFunds", "insufficient funds"),
            ("FeeTooLow", "fee too low"),
            ("maxFeePerGas too low", "max fee per gas too low"),
            ("txpool is full", "txpool is full"),
        ];
        for (message, expected) in cases {
            assert_eq!(words(message).join(" "), expected, "{message}");
        }
    }
}

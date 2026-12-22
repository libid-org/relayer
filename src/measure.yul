// Runs calls and returns the gas each used, for a node without `eth_simulateV1`.
//
// `eth_call` places it, by a state override, at the relayer's own address, called by
// the relayer, so the wallet sees the caller and origin of a real send. Never deployed.
//
//   input   0x00 ‖ (len(data):32 ‖ target:32 ‖ value:32 ‖ data)*
//   output  timestamp:32 ‖ (len(result):32 ‖ result)*, result = success:32 ‖ gas:32 ‖
//           returndata, empty when the call could not be made
//
// Every call runs in a frame that reverts, so each starts from the same state, with the
// same slots, and its target, cold. Rebuild CODE in measure.rs: solc 0.8.30 --strict-assembly --optimize
// --evm-version cancun --bin src/measure.yul, the bytes after the first `fe`.
object "Measure" {
    code {
        datacopy(0, dataoffset("run"), datasize("run"))
        return(0, datasize("run"))
    }
    object "run" {
        code {
            // A refund to the relayer: end at once, as a call to an account without code.
            if iszero(calldatasize()) { stop() }

            // Our own frame: 0x01 ‖ target ‖ value ‖ data.
            if byte(0, calldataload(0)) {
                let target := calldataload(1)
                let value := calldataload(33)
                let size := sub(calldatasize(), 65)
                if lt(selfbalance(), value) { revert(0, 0) }
                calldatacopy(0, 65, size)
                let start := gas()
                let ok := call(gas(), target, value, 0, size, 0, 0)
                let used := sub(start, gas())
                mstore(0, ok)
                mstore(32, used)
                returndatacopy(64, 0, returndatasize())
                revert(0, add(64, returndatasize()))
            }

            mstore(0, timestamp())
            let out := 32
            for { let at := 1 } lt(at, calldatasize()) { } {
                let size := add(64, calldataload(at))
                mstore8(out, 1)
                calldatacopy(add(out, 1), add(at, 32), size)
                pop(call(gas(), address(), 0, out, add(size, 1), 0, 0))
                mstore(out, returndatasize())
                returndatacopy(add(out, 32), 0, returndatasize())
                out := add(out, add(32, returndatasize()))
                at := add(at, add(32, size))
            }
            return(0, out)
        }
    }
}

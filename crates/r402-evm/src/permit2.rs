use alloy_primitives::U256;

/// First invalid instant of an inclusive Permit2 deadline, saturating; `deadline >= u64::MAX` refuses the unreachable `now == u64::MAX` submission.
pub(crate) fn valid_until(value: U256) -> u64 {
    value.saturating_to::<u64>().saturating_add(1)
}

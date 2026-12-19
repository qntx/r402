use alloy_primitives::U256;

pub(crate) fn deadline(value: U256) -> u64 {
    value.saturating_to::<u64>()
}

pub(crate) fn valid_until(value: U256) -> u64 {
    deadline(value).saturating_add(1)
}

//! Shared round-trip helper for the wire-decoder fuzz targets.

use r402_core::wire::Message;

/// Decodes `data` as a `T` message; when it decodes, re-serialising must
/// succeed and re-decoding the serialisation must yield an equal value.
pub fn roundtrip<T>(data: &[u8])
where
    T: Message + PartialEq + core::fmt::Debug,
{
    if let Ok(msg) = T::from_json(data) {
        let bytes =
            serde_json::to_vec(&msg).expect("serialisation of a decoded message must succeed");
        let again = T::from_json(&bytes).expect("a re-serialised message must decode");
        assert!(msg == again, "round-trip mismatch: {msg:?} vs {again:?}");
    }
}

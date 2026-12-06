//! Decode-time size limits, one constant per bound, each with its reason.
//!
//! Every decoder in this crate checks the input length before parsing and
//! the field limits right after, so no network input can make it allocate
//! or recurse without bound.

/// Largest JSON message accepted by [`crate::wire::Message::from_json`].
///
/// A facilitator request carries one payload and one requirements object;
/// the largest scheme payloads (signed Solana or Stellar transactions) are a
/// few KiB. 256 KiB matches the body limit the 0.8 facilitator shipped with
/// and leaves room for extension data.
pub const MAX_JSON_BYTES: usize = 256 * 1024;

/// Largest base64 header value accepted by [`crate::header::decode`].
///
/// HTTP servers commonly cap the whole header block between 8 and 64 KiB; a
/// payment header above 64 KiB would be refused by the transport anyway.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Deepest JSON nesting accepted in any message.
///
/// The deepest structure the specifications define is an extension's JSON
/// Schema under `extensions.<key>.schema`; 32 levels leave ample room for it
/// while keeping recursive consumers of [`serde_json::Value`] shallow.
pub const MAX_JSON_DEPTH: usize = 32;

/// Most `accepts` entries in one `PaymentRequired`.
///
/// One entry per network and asset a seller offers; the TypeScript SDK
/// caps the array at 1024, which no deployment approaches. 256 keeps the
/// client's selection loop and the header size bounded.
pub const MAX_ACCEPTS: usize = 256;

/// Most entries in `/supported` `kinds`, and most signer patterns.
///
/// A facilitator lists one kind per scheme and network it serves; 1024
/// covers every network of every family with room to spare.
pub const MAX_KINDS: usize = 1024;

/// Most keys in an extensions object or an `EXTENSION-RESPONSES` value.
///
/// The specification defines fewer than twenty extensions.
pub const MAX_EXTENSIONS: usize = 64;

/// Longest identifier string: `asset`, `payTo`, `payer`, `transaction`,
/// extension keys, signer addresses and settlement keys.
///
/// The longest identifiers in the bindings (Canton party ids, Stellar muxed
/// accounts, Hedera transaction ids) stay well below 512 bytes.
pub const MAX_ID_BYTES: usize = 512;

/// Longest claimant key (`Idempotency-Key` on `/settle`).
///
/// The key is chosen by the resource server (r402-server sends 32 hexadecimal
/// characters for 128 random bits); 128 bytes leave room for UUIDs and
/// prefixed schemes while bounding what the ledger stores per key.
pub const MAX_CLAIMANT_KEY_BYTES: usize = 128;

/// Longest URL (`resource.url`, `resource.iconUrl`) accepted at decode.
///
/// 8 KiB is the request-line limit of common HTTP servers and proxies; a
/// resource URL longer than that cannot have been requested.
pub const MAX_URL_BYTES: usize = 8 * 1024;

/// Longest free-text field: `error`, `invalidMessage`, `errorMessage`,
/// `description` and `mimeType`.
///
/// These are diagnostics and display text, never parsed.
pub const MAX_TEXT_BYTES: usize = 4096;

/// Longest scheme identifier.
///
/// Scheme names in the specification are short words (`exact`, `upto`,
/// `batch-settlement`, `auth-capture`).
pub const MAX_SCHEME_BYTES: usize = 64;

/// Most decimal digits in an [`crate::amount::Amount`].
///
/// 78 digits hold every `uint256`, the widest integer any binding uses for
/// an atomic amount.
pub const MAX_AMOUNT_DIGITS: usize = 78;

/// Longest seller price string accepted by [`crate::price::Money`].
///
/// A price is a short decimal such as `$0.01`.
pub const MAX_PRICE_BYTES: usize = 64;

/// Most tags in `resource.tags`, as the core specification states.
pub const MAX_TAGS: usize = 5;

/// Longest `resource.serviceName` and longest tag, as the core
/// specification states (printable ASCII).
pub const MAX_DISPLAY_NAME_CHARS: usize = 32;

/// Longest `resource.iconUrl`, as the core specification states.
pub const MAX_ICON_URL_CHARS: usize = 2048;

# r402-mcp

`r402-mcp` — x402 payment transport adapters for the Model Context Protocol.

MCP payment signaling is part of tool results and metadata, not JSON-RPC
protocol errors: a payment-required answer is a tool result with
`isError: true`, payment payloads travel in request metadata, and settlement
receipts travel in result metadata. There is deliberately no 402 or
`-32042` protocol-error path on either side.

## Features

- `client`: `PayingClient`, a peer wrapper that probes unpaid, pays one
  strict-decoded offer through `r402-client` and retries once.

The feature-free `meta` module implements the wire shapes over `rmcp`'s
protocol types. Payment selection, verification, settlement ordering and
error codes stay in `r402-client`, `r402-server` and `r402-core`; no payment
logic is duplicated here.

## License

Licensed under either of MIT or Apache-2.0 at your option.

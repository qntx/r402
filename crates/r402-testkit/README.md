# r402-testkit

`r402-testkit` — test support for r402 (`publish = false`).

A manual clock and sleeper, a deterministic executor that also serves
as the [`Spawn`](r402_core::settle::Spawn) of tests, a scripted fake
facilitator mechanism and instrumented settlement and ledger wrappers,
the reference model of the settlement state machine, the differential
driver that checks the real driver and ledger against it under random
interleavings, ledger faults and crashes, the ledger conformance suite
every ledger backend runs, and the linearizability check of concurrent
ledger histories recorded with call intervals (several processes
sharing one durable ledger). A mechanism crate plugs into the
driver through the [`ScriptedChain`](differential::ScriptedChain) seam:
it scripts its chain's answers and the driver schedules its mechanism
exactly as it schedules the fake.

Nothing here is used outside tests.

## License

Licensed under either of MIT or Apache-2.0 at your option.

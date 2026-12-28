# Foo adapter and example host

This is an independent Cargo workspace. Read [the authoring guide](../../docs/harness-adapters.md) for the provider contract, build requirements, and status-only alternative.

Run from this directory with the dependencies cached and permission to bind a temporary Unix socket.

```sh
cargo test --frozen --test routing
```

The test starts a temporary Relay core, registers the linked adapter, launches an in-memory Foo session through the spawn registry, delivers a message, observes pending states via the bridge, checks namespace isolation and releases the session. It does not use a real provider, sign in or issue approval decisions. The example executable is a real daemon entry point. Running it is unnecessary for the test.

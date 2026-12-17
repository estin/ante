# ante-sdk

[![crates.io](https://img.shields.io/crates/v/ante-sdk.svg)](https://crates.io/crates/ante-sdk)
[![docs.rs](https://img.shields.io/docsrs/ante-sdk)](https://docs.rs/ante-sdk)
[![License](https://img.shields.io/crates/l/ante-sdk.svg)](https://github.com/AntigmaLabs/ante/blob/main/LICENSE)

Rust SDK for Ante.

A `Client` is one connection to an Ante host. It sends `Op`s and receives
`EventMsg`s; which session it drives is decided by the ops sent over it, never
by how it was opened.

```rust
let client = ante_sdk::connect("stdio".parse()?, ConnectOptions::default()).await?;
```

An `Endpoint` names where a host is reachable, never a session:

| Endpoint | The client | Host lifetime |
| --- | --- | --- |
| `stdio` | spawns `ante serve --stdio` as its own child | the connection's |
| `unix:<path>` | dials the socket file of an `ante serve --sock` host | someone else's |
| `ws://<addr>`, `wss://<addr>` | dials an `ante serve --ws` host, presenting `ConnectOptions::token` as its bearer | someone else's |

Plain `ws://` is dialed only to a loopback host; anywhere else must be
`wss://`, so the bearer token never crosses a network in clear. The WebSocket
connector is the `ws` feature, on by default; `wss://` and its TLS stack are
the opt-in `wss` feature.

A process that hosts sessions itself obtains the same `Client` type from its
host directly; the in-process channel carries the same wire types the remote
codecs serialize.

## Editing conversation context

The context API exposes conversation messages without exposing the host's
system prompt or tool configuration. A client can fetch a revisioned snapshot,
edit its messages, and submit the replacement. The host must implement the
`GetContext` and `ReplaceContext` protocol operations for this to work. Older
hosts do not support them.

```rust
let request_id = client.request_context().await?;
while let Some(event) = client.next_event().await {
    if event.parent == Some(request_id) {
        if let ante_sdk::protocol::Evt::ContextSnapshot(mut context) = event.event {
            context.messages.retain(|message| {
                message.0.get("role").and_then(|role| role.as_str()) != Some("tool")
            });
            client.replace_context(context).await?;
            break;
        }
    }
}
```

The replacement includes the snapshot revision. The host can reject it if the
conversation changed or a turn is running. Keep provider-specific message
fields intact when editing. Context replacement changes the transcript sent to
the model; it does not change the saved event history or session instructions.

Part of [Ante](https://github.com/AntigmaLabs/ante), a self-contained agent runtime by [Antigma Labs](https://antigma.ai).

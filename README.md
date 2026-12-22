<h1 align="center">
    Nexigon
</h1>
<h4 align="center">
    Fleet Management for Connected Devices
</h4>
<p align="center">
  <a href="https://github.com/nexigon/nexigon/actions"><img alt="Pipeline Status Badge" src="https://img.shields.io/github/actions/workflow/status/nexigon/nexigon/pipeline.yml"></a>
</p>

[Nexigon](https://nexigon.dev) is a fleet management platform for connected devices. This repository contains its open-source components:

- [**Nexigon Agent**](crates/apps/nexigon-agent): On-device agent that connects devices to the Nexigon platform.
- [**Nexigon CLI**](crates/apps/nexigon-cli): Command-line interface for managing devices, projects, and deployments.
- [**Rust SDK**](crates/libs): Client libraries and API bindings for integrating with Nexigon.

## Getting Started

For documentation and guides, visit [docs.nexigon.dev](https://docs.nexigon.dev).

To call Nexigon Hub from Rust, see the [client example](crates/libs/nexigon-client/src/lib.rs).
After [setting up the development tools](#development), run `mise run doc`
and open `target/doc/nexigon_client/index.html` to browse the API locally.

## NixOS

The flake provides an agent package and NixOS service module. See
[NixOS Agent Integration](nix/README.md) for configuration and provisioning options.

## Device Pairing

A Nexigon Hub instance is the server that manages a fleet and receives agent
connections. Its UI displays a one-time pairing value containing the Hub domain
and pairing key. Send that value unchanged to an unpaired agent so it connects
to the same instance:

```sh
curl --data "HUB_DOMAIN,PAIRING_KEY" http://DEVICE_ADDRESS:6947/pair
```

The agent converts the Hub domain to an HTTPS endpoint. If the pairing value
omits the domain, the agent instead tries the Hub endpoints from its
provisioning configuration.

## Device Connections

Nexigon Agent uses the address saved during pairing or set in `hub-url`.
With HTTPS certificate verification enabled, the running agent uses its
deployment token and client certificate to ask Nexigon Hub which nodes can
accept its persistent WebSocket. Allow outbound connections to the configured
address and every node your operator advertises.

Nexigon Hub supplies a preferred node and can include fallback addresses.
Nexigon Agent repeats discovery when it reconnects. If discovery is disabled
or Nexigon Hub predates discovery, the agent opens its WebSocket at the
configured address.

## Development

Install [mise](https://mise.jdx.dev/) and Nix with flakes enabled, then run:

```sh
mise install
mise run check
mise run test
```

Use `mise run build [target]` to build binary archives. Cross-compilation with
`--cross` also requires Cross and its supported container runtime.

### Build an Agent for a Small Image

Cargo enables all integration features by default. To omit them all, run
the following command from the repository root. On Linux, the agent still
supports pairing, telemetry, remote commands, terminal access and configured
TCP forwarding. Using Rugix Apps exports to authorize forwarding requires
`rugix-apps`.

```sh
cargo build --locked --release -p nexigon-agent --no-default-features
```

Add back only the integrations your image needs with `--features`. For
example, to keep OTA updates through Rugix Ctrl or RAUC, add
`--features system-updates`. The other features are `docker`, `firewall`,
`network` (NetworkManager), `rugix-apps`, `system-runtime` and `systemd`.

For a Yocto recipe named `nexigon-agent` that inherits the `cargo` class,
select a source revision that includes these features. For example, to
include only the system update integration, add this line to `local.conf`:

```bitbake
CARGO_BUILD_FLAGS:append:pn-nexigon-agent = " -p nexigon-agent --no-default-features --features system-updates"
```

Cargo selects which integrations the binary supports. Enable the ones you
need in the [agent configuration](crates/apps/nexigon-agent/schemas/config.sidex).
For example, to use RAUC, set `integrations.rauc.system-updates.enabled = true`.
For Rugix Ctrl, set `integrations.rugix.system-updates.enabled = true` instead.

If an enabled integration requires a missing Cargo feature, the agent fails
at startup and names that feature. Disabled sections can stay in a
configuration shared across images. Platform restrictions still apply. For
example, `network` and `system-runtime` require Linux.

### Rust Workspace

Nexigon Hub exposes typed API operations called actions. The CLI and agent
can share commands because both the WebSocket client and the local client
implement the [RPC library](crates/libs/nexigon-rpc)'s `Execute` trait.
The WebSocket client calls Nexigon Hub directly with the configured
credentials. On a device, the local client sends actions to the agent over
a Unix socket. The agent forwards them over its existing WebSocket connection.
Nexigon Hub authorizes these calls under the device's identity.

| If you are changing | Start in |
| --- | --- |
| Action inputs, outputs or names | [API schemas](crates/libs/nexigon-api/schemas) and the [action list](crates/libs/nexigon-api/src/lib.rs) |
| Authentication or connection setup | [Client](crates/libs/nexigon-client) |
| Request and response framing | [RPC](crates/libs/nexigon-rpc) |
| Channels, flow control or connection deadlines | [Multiplex and its in-memory example](crates/libs/nexigon-multiplex/src/lib.rs) |
| Remote command and terminal frames | [Agent protocol](crates/libs/nexigon-agent-protocol) |
| The Unix socket for local clients | [Agent API](crates/libs/nexigon-agent-api) |
| Repository commands shared by both binaries | [Common](crates/libs/nexigon-common) |
| Agent credentials and certificates | [Credentials](crates/apps/nexigon-agent/src/credentials.rs) and [device identity](crates/apps/nexigon-agent/src/identity.rs) |
| Agent startup and integration lifetimes | [Startup](crates/apps/nexigon-agent/src/run/startup.rs) and [integrations](crates/apps/nexigon-agent/src/run/integrations.rs) |
| Agent reconnection and incoming channels | [Connection loop](crates/apps/nexigon-agent/src/run/mod.rs), [session startup](crates/apps/nexigon-agent/src/run/session.rs) and [channel handling](crates/apps/nexigon-agent/src/run/channels.rs) |

Edit the Sidex schemas for the [API](crates/libs/nexigon-api/schemas),
[agent configuration](crates/apps/nexigon-agent/schemas) or
[CLI configuration](crates/apps/nexigon-cli/schemas). Cargo generates Rust
bindings during the build. Run `mise run generate` to refresh the published
schemas and OpenAPI description after changing a contract. `mise run check`
compares the generated files with the checked-in copies.

Run `mise exec -- cargo test -p nexigon-multiplex` to exercise the connection
state machine and in-memory transport without a live Nexigon Hub instance.
Run `mise run doc` to generate the Rust documentation, including private items.

## Security

For information about reporting security vulnerabilities, see [SECURITY.md](SECURITY.md).

## Licensing

This project is licensed under either [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache 2.0 license, shall be dual licensed as above, without any additional terms or conditions.

---

Made with ❤️ by [Silitics](https://www.silitics.com)

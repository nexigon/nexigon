# Nexigon Agent and CLI

With this release, you can follow a device command's output while it runs.
Five experimental integrations extend what Nexigon Agent can do on a device.
You can diagnose systemd services, control incoming connections, investigate
device health, manage containers and Compose stacks, and configure Ethernet
and Wi-Fi connections.

## Before Upgrading

Live command output and the new integration pages require support in both
Nexigon Agent and Nexigon Hub. On a self-hosted instance, enable the
integrations you want to use. The five instance features are off by default,
and each integration also requires opt-in in the agent configuration at
`/etc/nexigon/agent.toml` by default.

For example, to manage systemd units, set `systemd = true` under
`[instance.features]` in the Nexigon Hub configuration and `enabled = true`
under `[integrations.systemd]` on each device. If the device image installs
the `nexigon-systemd` recipe, remove it when you enable the integration. The
agent provides its own commands to list and restart units.

## Live Command Output

On a device's **Commands** page, choose **Run with streaming** when a command
offers it. You can follow output as it arrives, for example while reproducing
a problem that a service writes to its journal. Choose **Stop** to cancel the
command.

To add live output to a custom command, declare a `[stream]` table in its
definition and write JSON `Item` records to stdout. Use an `Output` record
for the final result, which ordinary runs and fleet operations still record.
See [Create a Device Command](https://docs.nexigon.dev/next/devices/commands#add-live-output).

## systemd

The agent reports failed and managed units and records an event when it
detects a new failure. Open the device's **Services** page to inspect units,
follow their journal records, and restart services. You can also see when a
timer will run and start its associated unit immediately.

Set the desired state on a device or through a profile to keep selected units
running or stopped. Set `deny` in `[integrations.systemd]` to hide units by
name or pattern. The agent also protects its own unit from changes. See
[Manage systemd Units](https://docs.nexigon.dev/next/preview/systemd).

## Firewall

The agent reports nftables tables and firewalld zones and policies. If you
set `manage = true` under `[integrations.firewall]`, the agent blocks incoming
connections unless a rule allows them, including connections to ports
published by containers. You can set rules for one device or through a
device profile.

On images that manage their firewall, run `nexigon-agent firewall restore`
before the network starts to apply the last saved rules or the initial rules
for provisioning. See
[Control Incoming Connections](https://docs.nexigon.dev/next/preview/firewall).

## System Runtime

On Linux, the agent evaluates records that describe a device's components and
health checks in the System Runtime Specification format. Open **Components**
to see what software the device runs and whether its component requirements
are met. Open **Health** to see which checks need attention and when their
states changed. A boot grace period gives checks time to report their first
result after startup.

Enable the integration with `[integrations.system-runtime]`. By default, the
agent publishes the `nexigon.agent.hub` health check for its connection to
Nexigon Hub. To track the agent as a component, declare it in the records of
the system image that provides it. See
[Monitor Device Health](https://docs.nexigon.dev/next/preview/system-runtime).

## Docker

The agent can inspect and manage a Docker or Podman engine over a Unix
socket. Enable `[integrations.docker]` to inspect containers, follow their
logs, and view resource usage. Set `exec = true` for container consoles and
`stacks = true` to deploy Compose stacks. A device or profile can keep a
stack in a desired state. Set `read-only = true` for inspection only.

Nexigon Agent and CLI are available on Windows. The Docker integration
requires Unix sockets and is unavailable on Windows. See
[Manage Containers with Docker](https://docs.nexigon.dev/next/preview/docker).

## Network Management

On Linux, enable `[integrations.network]` to inspect interfaces and manage
Ethernet and Wi-Fi profiles that Nexigon Agent creates through NetworkManager.
The agent tries each connection change under a NetworkManager checkpoint.
It confirms the change only after verifying a fresh connection to Nexigon
Hub, so NetworkManager can restore the previous settings if the device
loses remote access during the trial.

Use `protected-interfaces` to keep selected interfaces under local control.
Anyone with read access to a device can retrieve the Wi-Fi credentials
stored in its properties. See
[Manage Device Networking](https://docs.nexigon.dev/next/preview/network).

## App Web Interfaces

Apps can declare their web interfaces as exports in their Rugix manifest. Set
`allow-exports = true` under `[integrations.rugix.apps]` to show them on a
device's **Applications** page and open them through Nexigon Hub. The agent
then permits forwarding to the ports of the active apps' exports. Before it
forwards a new connection to a port that only an app export permits, it
confirms with Rugix Ctrl that an app still exports the port, unless it did so
in the last 10 seconds. App
exports require Rugix Ctrl 1.6 or later. See
[App Web Interfaces](https://docs.nexigon.dev/agent/next/integrations/rugix-apps#app-web-interfaces).

Exports in the agent configuration describe a service like app exports, with
`id` and an optional `title`. `name` is deprecated but keeps working. The
title defaults to `name`, if set, and to `id` otherwise.
The agent disables an export with an invalid identifier or title and logs
why.

## CLI and SDK

This release adds no Nexigon CLI commands or options. SDK and API clients
that process combined device status should handle the new `unknown` status.
Clients that read the exports in `dev.nexigon.system.info` should prefer
`title` over the deprecated `name` and skip exports with unknown protocols.
Nexigon Hub displays `warning` and `error` as **Degraded** and **Unhealthy**.
The `dev.nexigon.system.health` property can also include `since` and
`issues` to show when the state began and which checks need attention.
The experimental `healthIssue` filter selects connected devices that report
an issue for a given check.

See the [changelog](https://github.com/nexigon/nexigon/blob/main/CHANGELOG.md)
for the full list of changes.

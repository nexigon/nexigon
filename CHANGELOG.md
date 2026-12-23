# Changelog

## Unreleased

### Agent

- Stream JSON items from opted-in device commands during interactive
  invocations. Closing the interactive connection cancels the command.
- Add the systemd integration, enabled with `[integrations.systemd]`. The
  Agent talks to systemd through the system bus. It keeps the units listed in
  `dev.nexigon.systemd.config` running or stopped, publishes the state of the
  system, its failed units, and its managed units in
  `dev.nexigon.systemd.status` when they change, and records an event in the
  `systemd` category when a unit fails while it runs. The built-in
  `nexigon.systemd.list-units`, `get-unit`, `start`, `stop`, `restart`,
  `reload`, `logs`, and `check` commands list, inspect, and change units, show
  the next run of calendar and monotonic timers, and read journal records.
  An interactive invocation of `nexigon.systemd.logs` that requests a stream
  follows the journal and streams new records as the unit logs them.
  `deny` hides units by name or pattern, and the Agent does not change the unit
  in which it runs. The integration replaces the script-based commands of the
  `nexigon-systemd` recipes.
- Add the firewall integration, enabled with `enabled = true` in
  `[integrations.firewall]`. The
  Agent reports the firewalls of the device in `dev.nexigon.firewall.status`:
  the tables of the nftables ruleset, attributed to Nexigon, firewalld,
  Docker, or iptables, and the zones and policies of firewalld, which it reads
  with `busctl`. With `manage = true`, the Agent also blocks incoming
  connections in its own nftables table `inet nexigon` unless a rule of
  `dev.nexigon.firewall.config` allows them, both to the device and to ports
  that containers publish. The property applies to `defaults` in the
  integration configuration as a JSON merge patch. Until the device first
  applies its configuration, the `initial` rules apply, for example to allow
  pairing, and they apply again when the Agent returns to provisioning. The
  Agent restores its table when it is missing or its chains no longer have the
  expected number of rules, and reports the rules whose ports a firewalld zone
  blocks as conflicts. The `nexigon.firewall.check` command requests an
  immediate check, and `nexigon.firewall.dump` returns the complete ruleset.
- Add `nexigon-agent firewall restore`, which applies the rules that the Agent
  applied last, or the initial rules. Run it from a boot service before the
  network is configured.
- Add the System Runtime integration, enabled with
  `[integrations.system-runtime]` on Linux. The Agent reads the records of the
  System Runtime Specification on the device, checks the compatibility of the
  components, evaluates the health checks, and reports the results in
  `dev.nexigon.system-runtime.report` and the health of the device in
  `dev.nexigon.system.health`. The Agent tries to publish when results change,
  after 30 minutes by default for unchanged reports, and when the
  `nexigon.system-runtime.refresh` command runs. Set `refresh-interval-secs`
  to change the interval.
  `health-node` names the health check that represents the device. The Agent
  also publishes the health check `nexigon.agent.hub`, which is healthy while
  it is connected to Nexigon Hub. The Agent declares no component of its own;
  the system image that provides it declares it.
  The report records since when the device and its checks have their states and
  their recent changes. The Agent attempts each batch of up to 20 changes once
  as device events in the `system-runtime` category, with optional `node` and
  `previous` attributes. Warnings and errors can appear in **Recent Alerts**.
- Mark checks awaiting their first result of the current boot as pending for
  120 seconds by default.
  Configure the default with `default-boot-grace-secs` (0 disables it).
  Pending checks and unknown devices whose issues are all pending checks keep
  their history and `since` timestamps. When they stop pending, the Agent records
  changes against their previous state.
- Add the experimental Docker integration, enabled with `enabled = true` in
  `[integrations.docker]`, which lets Nexigon Hub manage the containers,
  images, volumes, networks, and Compose stacks of a Docker or Podman engine
  through the `nexigon.docker.*` commands. Consoles in containers require
  `exec = true` and deploying stacks `stacks = true`. `read-only = true`
  restricts the integration to inspection. With stacks enabled, the Agent
  keeps the stacks in a protected `dev.nexigon.docker.config` in their desired
  state and reports their status in `dev.nexigon.docker.status`.

- Add experimental network management on Linux through NetworkManager.
  Enable it in `[integrations.network]` to report interfaces and manage
  protected Ethernet and Wi-Fi connection profiles. The agent applies each
  change under a checkpoint and verifies a fresh connection to Nexigon Hub
  before saving the profile. `protected-interfaces` keeps named interfaces
  under local control.
- Report the exports of Rugix apps, such as their web interfaces, in
  `dev.nexigon.rugix-apps.status` and permit TCP forwarding to their ports
  with `allow-exports = true` in `[integrations.rugix.apps]`. Apps declare
  exports in their manifest, which Rugix Ctrl reports for the active
  generation. Before forwarding a new connection to a port that only an app
  export permits, the Agent confirms with Rugix Ctrl that the app still exports
  it, unless it did so in the last 10 seconds.
- Describe `[[exports]]` in the agent configuration like the exports of Rugix
  apps, with `id` and an optional `title`. `name` is deprecated and keeps
  working as the title. The Agent disables an export with an invalid or
  duplicate `id` or an invalid `title` and logs why, and ignores a path that
  does not start with a single `/` or that contains a query, a fragment, or
  whitespace.

- Support post-quantum ML-DSA device keys (FIPS 204). Set
  `ssl-key-algorithm` to `ml-dsa-44`, `ml-dsa-65`, or `ml-dsa-87` to have the
  Agent generate an ML-DSA key instead of an ECDSA P-256 key, or to
  `ecdsa-p384` for an ECDSA P-384 key. Signer scripts may also hold ML-DSA
  keys; for them, `sign` returns a pure ML-DSA signature over the message with
  an empty context.
- The Nix package builds with nixpkgs 26.11, which links AWS-LC from nixpkgs
  instead of building the vendored copy.
- The NixOS module puts Docker on the service path when the Rugix apps
  integration and Docker are both enabled, because Rugix Ctrl runs `docker` for
  Compose apps.

### SDK

- Add `exports` to the status of an app in `dev.nexigon.rugix-apps.status`.
- Add `id` and `title` to the HTTP exports of `dev.nexigon.system.info` and a
  fallback for exports with later protocols. `name` is deprecated in favor of
  `title`.

- Add `unknown` and a fallback for later statuses to the health statuses of
  `dev.nexigon.system.health`, and add `unknown` to the combined status of
  devices.
- Add `since` and `issues` to `dev.nexigon.system.health`, and the unstable
  `health_issue` condition to device filters.

## 0.7.0 (2026-11-22)

See the [release notes](releases/v0.7.0.md).

### Agent

- Add system updates with Rugix Ctrl and RAUC, enabled with
  `[integrations.rugix.system-updates]` or `[integrations.rauc.system-updates]`.
  The Agent follows the desired state in `dev.nexigon.ota.config`, reports
  progress in `dev.nexigon.ota.status`, and supports holds, maintenance
  windows, spreads, retries, and checkpoint releases. `asset` in the
  integration configuration or in `dev.nexigon.ota.config` chooses the asset
  that a device installs from each version. It defaults to the bundle of the
  running system, such as `<system>.rugixb`. A version without the asset
  blocks the update with the code `no-asset`.
- Add the Rugix Apps integration, enabled with `[integrations.rugix.apps]`.
  The Agent installs, updates, starts, stops, and removes the apps listed in
  `dev.nexigon.rugix-apps.config` and reports the status of all apps in
  `dev.nexigon.rugix-apps.status`. It installs the bundle for the device's
  architecture, `<app>-<arch>.rugixb` by default, and supports holds,
  maintenance windows, spreads, and retries. Outside a maintenance window, it
  installs new versions without activating them. An app that should run
  starts again when its workload stopped, for example after a reboot. After an
  update, the Agent removes old versions except for the number of previously
  running versions that the `gc` policy or `gc.keep` in the integration
  configuration keeps, 1 by default. An app with an invalid configuration
  stays as it is, while the other apps reach their desired states. The
  integration requires Rugix Ctrl 1.4 or later.
- Both integrations publish their status with compare-and-swap, so that a
  concurrent change, such as a failure count cleared in Nexigon Hub, starts a
  new check instead of being overwritten. A failure count resets when the
  version or the effective configuration changes. The status reports the
  reason of a failed attempt as `failureCode`, such as `rolled-back`, and the
  optional features that the integration supports as `capabilities`. System
  updates and app changes do not run at the same time.
- Truncate the error text that the Agent attaches to its own system update
  and app events to 2 KiB, since Nexigon Hub limits the size of events.
- The `nexigon.ota.check` and `nexigon.rugix-apps.check` commands start an
  immediate check whenever their integration is enabled. `[commands]` enables
  only custom commands.
- The Rugix Apps integration offers the `nexigon.rugix-apps.start`, `stop`,
  `rollback`, and `remove` commands for apps that the configuration does not
  manage. They take the same input as the commands of the earlier
  `nexigon-rugix-apps` recipes and reject managed apps, whose state the
  configuration determines.
- The `nexigon.rugix-apps.logs` command returns the most recent log records of
  an app, 100 by default and up to 1000, with Rugix Ctrl 1.4.1 or later. The
  Agent cuts messages after 2 KiB and omits the oldest records, so that the
  output fits the 64 KiB that Nexigon Hub stores for an operation's command
  step by default.
- The property formats of both integrations are stable. Later versions only add
  optional fields, states, capabilities, and codes, which readers accept as
  unknown values, so that an Agent can read a status that a newer Agent wrote,
  for example after a rollback to an older system. Each property has a
  `formatVersion`, 1 when absent, which a change increments if earlier readers
  must not interpret it. The Agent does not apply a configuration with a later
  format version and reports the blocked code `unsupported-config-format`.
- Stopping the Agent interrupts a system update or app installation in
  progress, and the next check reports it as a failed attempt. RAUC finishes
  an interrupted installation in the background, so the next check waits for
  it and keeps the running system active. A lost connection or a hold lets an
  installation finish. The Agent handles SIGTERM,
  so service managers stop it gracefully. Calls of `rugix-ctrl`, `rauc`, and
  `systemctl` fail after 10 minutes, except installations, which include the
  download.
- The systemd unit of the installer gives the Agent 30 seconds to stop and no
  longer refers to a PID file.
- The NixOS module puts Rugix Ctrl and RAUC on the service path when the
  configuration enables their integrations.
- Hosts that run the Agent in-process can provide their own update system
  through the `SystemUpdater` trait. `run_with_connection` takes `RunOptions`
  instead of the readiness channel.
- Reconnect to Nexigon Hub when the connection is lost or cannot be
  established, instead of exiting. Before each attempt after the first, the
  Agent waits for a random delay of up to 30 seconds, doubling after each
  failed attempt up to 10 minutes. A `Retry-After` header of Nexigon Hub
  extends the delay by up to 10 minutes. Configure the delays and the connect
  timeout in the new `[connection]` section. Terminals, TCP forwarding, and
  command handler channels end with the connection. The system update and app
  integrations, operation polling, and the local API keep running, and a
  command step of an operation keeps running through a lost connection.
- Add `nexigon-agent status`, which prints the connection state and device ID
  of the running Agent as JSON, and the `status` endpoint of the local API.
  While the Agent is not connected, the local API rejects the `executor`
  endpoint with the new `HubUnavailable` error code.
- The Agent's `device`, `events`, and `repositories` commands use the
  connection of a running Agent through the local API and fail while it is not
  connected to Nexigon Hub. Without a running Agent, they connect on their own
  as before. They use the socket path from `[local-api]` in the configuration.
  The local `repositories create` command requires `--organization <org-id>`.
- Authenticate the Agent with a device private key held by hardware, such as a
  TPM, a PKCS#11 token, or the Raspberry Pi firmware, instead of a key file.
  Configure a signer script for the key in the new `[signer]` section. The
  Agent obtains the public key from the script and has it sign the device
  certificate and each TLS handshake. With a signer, the Agent does not
  generate a key file.
- The Agent invokes only Device API actions, except in its `repositories`
  commands.

### CLI

- Add `nexigon-cli auth status` to verify authentication and print the
  authenticated user or organization and token ID as JSON.
- Require `--organization <org-id>` for resource commands with a user token.
  Organization API tokens infer their organization and reject a conflicting
  option. `projects list` lists projects in the selected organization.
  Resource lookups outside that organization return `NotFound`.
- Replace the positional organization in `projects create <org-id> <name>` and
  `repositories create <org-id> <display-name>` with `--organization <org-id>`.
  With an organization API token, omit the option.
- Set a repository's path name with `repositories create --path-name` and
  `repositories set-path-name`. Within an organization, repository names in
  paths are path names.
- Define checkpoint releases with `repositories versions create --base` and
  `repositories versions set-base`.
- Mark a version as a release with `repositories versions mark-release`, which
  protects it from deletion and package retention, and remove the mark with
  `repositories versions unmark-release`.
- `projects devices list` lists one page of devices, newest first. Use
  `--limit` and `--cursor` to page through large projects. This requires Hub
  2026.4.0 or later, and CLI 0.6.1 and earlier cannot list devices on that Hub.
- `repositories packages versions list` lists one page of versions, newest
  first. Use `--limit` and `--cursor` to page through them and `--search` to
  find versions by name, ID, or tag. The new `repositories packages tags list`
  lists the tags of a package and their versions with the same options. Both
  require Hub 2026.4.0 or later.
- Fix a stack overflow of `actions execute` in debug builds.

### API

- API clients can select an organization with the `X-Nexigon-Organization`
  request header.
- Mark the actions of the Device API, which remain backward compatible for at
  least five years, and of the Admin API, which require instance administrator
  permissions and change more often. The Rust, TypeScript, and Python API
  types document the API they belong to.
- Add the Admin API actions `users_Deactivate`, `users_Reactivate`,
  `organizations_Deactivate`, and `organizations_Reactivate`. User and
  organization queries return a `deactivation` field for deactivated accounts
  and organizations.
- Assign device profiles in the modes `latest`, `pinned`, or `rollout`, and roll
  out profile revisions in stages with `profiles_StartRollout` and related
  actions. `devices_SetProfiles`, `devices_UpdateProfiles`, and
  `devices_GetDetails` take or return profile assignments instead of profile
  IDs.
- Redesign fleet operations. Selectors, step conditions, and waits take
  expressions, and targets are released in stages with guards, spreads, and
  soak times. `fleet_HaltOperation`, `fleet_ResumeOperation`,
  `fleet_ReleaseOperationStage`, and `fleet_CloseOperation` replace
  `fleet_PauseOperation` and `fleet_AdvanceOperationStage`. The `DeviceTask`
  step is removed. Agent 0.6 keeps running the commands of fleet operations.
- Remove the unstable `vulnerabilities_*` actions. Nexigon Hub indexes SBOMs
  linked through `relations.sbom` automatically and manages vulnerabilities in
  its web interface. `relations.vdr` and `relations.vex` are no longer indexed;
  import VEX documents for a package instead.
- Document the size limits of Nexigon Hub on the affected API fields. By
  default, Nexigon Hub rejects property values, profile values, step values,
  command inputs, metadata, and property schemas above 64 KiB, events above
  4 KiB, batches of more than 1000 events, and device token claims above 4 KiB.
  Add `omittedOutputBytes` to the state of operation steps, which holds the size
  of a command output that exceeded the limit and was not stored.
- Write 64-bit integers beyond ±(2^53 − 1) as decimal strings and non-finite
  floats as `NaN`, `+Infinity`, or `-Infinity` in JSON. Readers accept both
  forms.
- The Python API types represent variant cases without a payload as strings,
  such as `"Forbidden"`, instead of classes, such as
  `ActionErrorKind_Forbidden`.

### Dependencies

- Update Sidex to 0.6.1.

- Update Tokio to 1.54.1 for RUSTSEC-2026-0386, which reports that
  `AsyncFd::new` violates I/O safety.

## 0.6.1 (2026-10-21)

- Verify all HTTPS connections against the operating system's trust store.
  Pairing-key provisioning, repository asset uploads, and OTLP export previously
  also trusted roots compiled into the binary, including
  `emSign ECC Root CA - G3`, to which the compromised eMudhra intermediates
  chain.
- Reject certificate chains containing the compromised eMudhra intermediate keys
  by updating `rustls-webpki` to 0.103.16.
- Update Rustls to 0.23.46.

See the [release notes](releases/v0.6.1.md).

## 0.6.0 (2026-09-18)

- Add optional pairing-key provisioning on port 6947 and persist provisioned
  credentials.
- Add a Nix package and NixOS service module for the Agent.
- Harden remote terminal setup by dropping and verifying all credentials before
  execution and by supplying a minimal environment. Fix terminal startup when
  the Agent runs as the target non-root user without supplementary groups.
- Require an explicit TCP forwarding policy. HTTP exports permit their own
  ports, and devices can opt in to forwarding all ports.
- Increase the default multiplex capacity to 512 channels and announce usable
  forwarding capacity to compatible Hubs, addressing proxy 502s under bursty
  workloads when used with Hub 2026.3.2.
- Make multiplex channel capacity and the channel-open rate configurable.
- Reject excess channel-open bursts without disconnecting the Agent.
- Replace `dangerous-disable-tls` with separate opt-ins for plaintext transport
  and invalid HTTPS certificates.
- Allow the CLI to authenticate with organization API tokens and add the Hub
  installer with exact, stable, and rolling release selection.
- Publish checksums and CycloneDX SBOMs with GitHub release assets.

See the [release notes and migration instructions](releases/v0.6.0.md).

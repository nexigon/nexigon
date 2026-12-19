//! Device operations and HTTP proxy URLs.

use anyhow::Context;
use clap::Parser;
use nexigon_api::types::devices;
use nexigon_client::Execute;
use nexigon_common::execute_and_print_json;
use nexigon_ids::ids::DeviceId;
use nexigon_ids::ids::ProjectId;

use crate::write_json_line;

/// Devices subcommand.
#[derive(Debug, Parser)]
pub enum DevicesCmd {
    /// Get device details.
    Info {
        /// Device ID.
        device: DeviceId,
    },
    /// Create a device.
    Create {
        /// Project ID.
        project: ProjectId,
        /// Device fingerprint.
        fingerprint: devices::DeviceFingerprint,
    },
    /// Delete a device.
    Delete {
        /// Device ID.
        device: DeviceId,
    },
    /// Rename a device.
    Rename {
        /// Device ID.
        device: DeviceId,
        /// New device name.
        name: Option<String>,
    },
    /// Properties subcommand.
    #[clap(subcommand)]
    Properties(DevicePropertiesCmd),
    /// Manage device certificates.
    #[clap(subcommand)]
    Certificates(DeviceCertificatesCmd),
    /// Manage device connections.
    #[clap(subcommand)]
    Connections(DeviceConnectionsCmd),
    /// Manage device events.
    #[clap(subcommand)]
    Events(DeviceEventsCmd),
    /// Manage on-demand device commands.
    #[clap(subcommand)]
    Commands(DeviceCommandsCmd),
}

/// Device properties subcommand.
#[derive(Debug, Parser)]
pub enum DevicePropertiesCmd {
    /// List device properties.
    List {
        /// Device ID.
        device: DeviceId,
    },
    /// Set a device property.
    Set {
        /// Device ID.
        device: DeviceId,
        /// Name of the property.
        name: String,
        /// Value of the property.
        value: String,
        /// Indicates whether the property should be protected.
        #[clap(long)]
        protected: Option<bool>,
    },
    /// Get a device property.
    Get {
        /// Device ID.
        device: DeviceId,
        /// Name of the property.
        name: String,
    },
    /// Remove a device property.
    Remove {
        /// Device ID.
        device: DeviceId,
        /// Name of the property.
        name: String,
    },
}

/// Device certificates subcommand.
#[derive(Debug, Parser)]
pub enum DeviceCertificatesCmd {
    /// Add a device certificate.
    Add {
        /// Device ID.
        device: DeviceId,
        /// Certificate fingerprint.
        fingerprint: devices::CertificateFingerprint,
        /// Initial certificate status.
        #[clap(long, value_parser = parse_device_certificate_status)]
        status: Option<devices::DeviceCertificateStatus>,
    },
    /// Delete a device certificate.
    Delete {
        /// Device certificate ID.
        certificate: devices::DeviceCertificateId,
    },
    /// Set a device certificate status.
    SetStatus {
        /// Device certificate ID.
        certificate: devices::DeviceCertificateId,
        /// New certificate status.
        #[clap(value_parser = parse_device_certificate_status)]
        status: devices::DeviceCertificateStatus,
    },
}

/// Device connections subcommand.
#[derive(Debug, Parser)]
pub enum DeviceConnectionsCmd {
    /// List device connections.
    List {
        /// Device ID.
        device: DeviceId,
        /// Limit the number of returned connections.
        #[clap(long)]
        limit: Option<u32>,
        /// Include only active connections.
        #[clap(long)]
        active_only: Option<bool>,
    },
}

/// Device events subcommand.
#[derive(Debug, Parser)]
pub enum DeviceEventsCmd {
    /// List device events.
    List {
        /// Device ID.
        device: DeviceId,
        /// Limit the number of returned events.
        #[clap(long)]
        limit: Option<u32>,
    },
}

/// Device commands subcommand.
#[derive(Debug, Parser)]
pub enum DeviceCommandsCmd {
    /// List on-demand commands for a device.
    List {
        /// Device ID.
        device: DeviceId,
    },
}

pub(crate) async fn run(cmd: DevicesCmd, executor: &mut impl Execute) -> anyhow::Result<()> {
    match cmd {
        DevicesCmd::Info { device } => {
            execute_and_print_json(
                executor,
                devices::GetDeviceDetailsAction::new(device),
                "getting device details",
            )
            .await
        }
        DevicesCmd::Create {
            project,
            fingerprint,
        } => {
            execute_and_print_json(
                executor,
                devices::CreateDeviceAction::new(project, fingerprint),
                "creating device",
            )
            .await
        }
        DevicesCmd::Delete { device } => {
            execute_and_print_json(
                executor,
                devices::DeleteDeviceAction::new(device),
                "deleting device",
            )
            .await
        }
        DevicesCmd::Rename { device, name } => {
            execute_and_print_json(
                executor,
                devices::SetDeviceNameAction::new(device).with_name(name.map(Into::into)),
                "renaming device",
            )
            .await
        }
        DevicesCmd::Properties(cmd) => properties(cmd, executor).await,
        DevicesCmd::Certificates(cmd) => certificates(cmd, executor).await,
        DevicesCmd::Connections(cmd) => match cmd {
            DeviceConnectionsCmd::List {
                device,
                limit,
                active_only,
            } => {
                execute_and_print_json(
                    executor,
                    devices::QueryDeviceConnectionsAction::new(device)
                        .with_limit(limit)
                        .with_active_only(active_only),
                    "querying device connections",
                )
                .await
            }
        },
        DevicesCmd::Events(cmd) => match cmd {
            DeviceEventsCmd::List { device, limit } => {
                execute_and_print_json(
                    executor,
                    devices::QueryDeviceEventsAction::new(device).with_limit(limit),
                    "querying device events",
                )
                .await
            }
        },
        DevicesCmd::Commands(cmd) => match cmd {
            DeviceCommandsCmd::List { device } => {
                execute_and_print_json(
                    executor,
                    devices::QueryDeviceCommandsAction::new(device),
                    "querying device commands",
                )
                .await
            }
        },
    }
}

async fn properties(cmd: DevicePropertiesCmd, executor: &mut impl Execute) -> anyhow::Result<()> {
    match cmd {
        DevicePropertiesCmd::List { device } => {
            execute_and_print_json(
                executor,
                devices::QueryDevicePropertiesAction::new(device),
                "querying device properties",
            )
            .await
        }
        DevicePropertiesCmd::Set {
            device,
            name,
            value,
            protected,
        } => {
            execute_and_print_json(
                executor,
                devices::SetDevicePropertyAction::new(
                    device,
                    name,
                    serde_json::from_str(&value)
                        .context("device property value must be valid JSON")?,
                )
                .with_protected(protected),
                "unable to set device property",
            )
            .await
        }
        DevicePropertiesCmd::Get { device, name } => {
            execute_and_print_json(
                executor,
                devices::GetDevicePropertyAction::new(device, name),
                "unable to get device property",
            )
            .await
        }
        DevicePropertiesCmd::Remove { device, name } => {
            execute_and_print_json(
                executor,
                devices::RemoveDevicePropertyAction::new(device, name),
                "unable to remove device property",
            )
            .await
        }
    }
}

async fn certificates(
    cmd: DeviceCertificatesCmd,
    executor: &mut impl Execute,
) -> anyhow::Result<()> {
    match cmd {
        DeviceCertificatesCmd::Add {
            device,
            fingerprint,
            status,
        } => {
            execute_and_print_json(
                executor,
                devices::AddDeviceCertificateAction::new(device, fingerprint).with_status(status),
                "adding device certificate",
            )
            .await
        }
        DeviceCertificatesCmd::Delete { certificate } => {
            execute_and_print_json(
                executor,
                devices::DeleteDeviceCertificateAction::new(certificate),
                "deleting device certificate",
            )
            .await
        }
        DeviceCertificatesCmd::SetStatus {
            certificate,
            status,
        } => {
            execute_and_print_json(
                executor,
                devices::SetDeviceCertificateStatusAction::new(certificate, status),
                "setting device certificate status",
            )
            .await
        }
    }
}

fn parse_device_certificate_status(
    status: &str,
) -> Result<devices::DeviceCertificateStatus, String> {
    match status {
        "pending" => Ok(devices::DeviceCertificateStatus::Pending),
        "active" => Ok(devices::DeviceCertificateStatus::Active),
        "rejected" => Ok(devices::DeviceCertificateStatus::Rejected),
        "revoked" => Ok(devices::DeviceCertificateStatus::Revoked),
        "conflict" => Ok(devices::DeviceCertificateStatus::Conflict),
        _ => Err("expected one of pending, active, rejected, revoked, conflict".to_owned()),
    }
}

/// HTTP reverse proxy command.
#[derive(Debug, Parser)]
pub(crate) enum HttpProxyCmd {
    /// Issue a URL.
    IssueUrl {
        /// Device to issue the URL for.
        device_id: DeviceId,
        /// Proxy domain.
        #[clap(long)]
        hostname: Option<String>,
        /// Proxy port.
        #[clap(long)]
        port: Option<u16>,
        /// Validity period.
        #[clap(long)]
        valid_for: Option<u32>,
    },
}

pub(crate) async fn run_http_proxy_command(
    cmd: HttpProxyCmd,
    executor: &mut impl Execute,
) -> anyhow::Result<()> {
    match cmd {
        HttpProxyCmd::IssueUrl {
            device_id,
            hostname,
            port,
            valid_for,
        } => {
            let output = executor
                .execute(
                    devices::IssueDeviceHttpProxyTokenAction::new(device_id)
                        .with_hostname(hostname.map(Into::into))
                        .with_port(port)
                        .with_valid_for_secs(valid_for),
                )
                .await
                .context("issuing HTTP proxy URL")??;
            write_json_line(&output)
        }
    }
}

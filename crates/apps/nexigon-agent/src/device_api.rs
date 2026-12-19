//! Access to the Device API of Nexigon Hub.
//!
//! Devices run released agent versions for years. Nexigon Hub keeps the actions of the
//! Device API backward compatible for at least five years, while other actions may change
//! sooner. The agent therefore invokes Nexigon Hub actions through [`DeviceExecutor`],
//! which accepts nothing else. The only exception is the repository commands, which
//! the agent shares with Nexigon CLI.

use anyhow::Context;
use anyhow::bail;
#[cfg(all(target_os = "linux", feature = "network"))]
use anyhow::ensure;
use nexigon_api::Action;
use nexigon_api::types::DeviceGroupMarker;
use nexigon_api::types::actor::Actor;
use nexigon_api::types::actor::GetActorAction;
use nexigon_client::ClientError;
use nexigon_client::ClientExecutor;
use nexigon_client::Execute;
use nexigon_client::ExecutionResult;
use nexigon_ids::ids::DeviceId;
use nexigon_multiplex::ConnectionRef;

/// Executor for actions of the Device API.
#[derive(Debug)]
pub struct DeviceExecutor<E = ClientExecutor>(E);

impl<E: Execute> DeviceExecutor<E> {
    /// Restrict `executor` to the Device API.
    pub fn new(executor: E) -> Self {
        Self(executor)
    }

    /// Execute the given Device API [`Action`].
    pub async fn execute<A: Action + DeviceGroupMarker>(
        &mut self,
        action: A,
    ) -> ExecutionResult<A::Output> {
        self.0.execute(action).await
    }

    /// Get the device identity and supported features for this authenticated session.
    pub(crate) async fn identity(&mut self) -> anyhow::Result<DeviceIdentity> {
        let response = self
            .execute(GetActorAction::new())
            .await
            .context("cannot execute GetActor")?
            .map_err(|error| anyhow::anyhow!("GetActor failed: {}", error.message))?;
        let Actor::Device(actor) = response.actor else {
            bail!("received unexpected actor type");
        };
        Ok(DeviceIdentity {
            id: actor.device_id,
            #[cfg(all(target_os = "linux", feature = "network"))]
            network_management_enabled: response.network_management_enabled == Some(true),
        })
    }

    /// Lift the restriction to the Device API.
    pub fn into_inner(self) -> E {
        self.0
    }
}

/// Connect a [`DeviceExecutor`] via the given [`ConnectionRef`].
pub async fn connect_device_executor(
    connection: &mut ConnectionRef,
) -> Result<DeviceExecutor, ClientError> {
    nexigon_client::connect_executor(connection)
        .await
        .map(DeviceExecutor::new)
}

/// Capabilities belong to the Hub that authenticated this device.
pub(crate) struct DeviceIdentity {
    pub(crate) id: DeviceId,
    #[cfg(all(target_os = "linux", feature = "network"))]
    network_management_enabled: bool,
}

#[cfg(all(target_os = "linux", feature = "network"))]
impl DeviceIdentity {
    pub(crate) fn require_network_management(&self) -> anyhow::Result<()> {
        ensure!(
            self.network_management_enabled,
            "Nexigon Hub does not advertise network management"
        );
        Ok(())
    }
}

/// Identify the device that Nexigon Hub authenticated on this connection.
pub(crate) async fn identify_device(connection: &mut ConnectionRef) -> anyhow::Result<DeviceId> {
    let mut executor = connect_device_executor(connection)
        .await
        .context("cannot open executor channel")?;
    Ok(executor.identity().await?.id)
}

//! Open an authenticated CLI session and resolve the organization for resource commands.

use std::path::PathBuf;

use anyhow::Context;
use nexigon_api::types::actor::GetActorAction;
use nexigon_api::types::actor::GetActorOutput;
use nexigon_client::ClientError;
use nexigon_client::ClientExecutor;
use nexigon_client::ClientToken;
use nexigon_client::connect_executor;
use nexigon_ids::ids::OrganizationId;
use nexigon_multiplex::ConnectionRef;
use tokio_util::task::AbortOnDropHandle;

use crate::config;
use crate::config::AuthenticationToken;
use crate::organization;

/// Authenticated CLI resources. Dropping the session also stops its connection driver.
pub(crate) struct Session {
    pub(crate) actor: GetActorOutput,
    pub(crate) executor: ClientExecutor,
    pub(crate) connection: ConnectionRef,
    pub(crate) driver: AbortOnDropHandle<Result<(), ClientError>>,
}

impl Session {
    /// Select the organization for a resource command and check the actor's access.
    pub(crate) async fn scoped(
        path: Option<PathBuf>,
        requested: Option<OrganizationId>,
    ) -> anyhow::Result<(Self, OrganizationId)> {
        let session = Self::connect(path, requested.as_ref()).await?;
        let organization = organization::select(&session.actor.actor, requested.as_ref())?;
        Ok((session, organization))
    }

    /// Authenticate without selecting an organization for status or raw actions.
    pub(crate) async fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let session = Self::connect(path, None).await?;
        organization::validate_actor(&session.actor.actor)?;
        Ok(session)
    }

    /// Organization API tokens already determine their scope at the Hub.
    async fn connect(
        path: Option<PathBuf>,
        requested: Option<&OrganizationId>,
    ) -> anyhow::Result<Self> {
        let config = config::load(path).await?;
        let organization_header = match &config.token {
            AuthenticationToken::UserToken(_) => requested.cloned(),
            AuthenticationToken::OrganizationApiToken(_) => None,
        };
        let connection = nexigon_client::ClientBuilder::new(
            config.hub_url.parse().context("invalid Nexigon Hub URL")?,
            ClientToken::from(config.token),
        )
        .with_organization(organization_header)
        .connect()
        .await
        .context("connecting to Nexigon Hub")?;
        let mut connection_ref = connection.make_ref();
        let driver = AbortOnDropHandle::new(tokio::spawn(connection.drive()));
        let mut executor = connect_executor(&mut connection_ref)
            .await
            .context("opening action executor")?;
        let actor = executor
            .execute(GetActorAction::new())
            .await
            .context("querying authenticated identity")??;

        Ok(Self {
            actor,
            executor,
            connection: connection_ref,
            driver,
        })
    }
}

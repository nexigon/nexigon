//! Dispatch a raw action by its public API name.

use std::pin::Pin;

use anyhow::Context;
use anyhow::bail;
use clap::Parser;
use nexigon_api::types::*;
use nexigon_api::with_actions;

use crate::write_json_line;

/// Actions command.
#[derive(Debug, Parser)]
pub(crate) enum ActionsCmd {
    /// Execute an action.
    Execute {
        /// Action to execute.
        name: String,
        /// Input to the action.
        input: String,
    },
}

// Keep the generated action dispatch out of the main future: its debug poll
// frame otherwise consumes stack space for every CLI command. The dispatch only
// selects a function, so that its frame does not grow with every action.
pub(crate) async fn run(
    cmd: &ActionsCmd,
    executor: &mut nexigon_client::ClientExecutor,
) -> anyhow::Result<()> {
    match cmd {
        ActionsCmd::Execute { name, input } => {
            macro_rules! select_action {
                ($(($name:literal, $variant:ident, $input:path, $output:path),)*) => {
                    match name.as_str() {
                        $(
                            $name => execute_action::<$input> as ExecuteActionFn,
                        )*
                        _ => {
                            bail!("unknown action: {name}");
                        }
                    }
                };
            }
            let execute = with_actions!(select_action);
            execute(executor, input).await
        }
    }
}

/// Function that executes an action given as JSON.
type ExecuteActionFn = for<'a> fn(
    &'a mut nexigon_client::ClientExecutor,
    &'a str,
) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>>;

/// Execute an action given as JSON and print its output as JSON.
fn execute_action<'a, A: nexigon_api::Action>(
    executor: &'a mut nexigon_client::ClientExecutor,
    input: &'a str,
) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> {
    Box::pin(async move {
        let action = serde_json::from_str::<A>(input).context("parsing action input")?;
        let output = executor.execute(action).await?;
        write_json_line(&output)
    })
}

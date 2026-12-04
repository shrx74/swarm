//! Driving a provider login: pseudo-terminal output to the screen, key presses to the program,
//! then a login check to see whether it worked.

use std::io::Write;
use std::time::Duration;

use swarm_platform::pty::PtyOutcome;
use swarm_providers::driver::{self, AgentContext, LoginSession};
use swarm_providers::{LoginStatus, Provider};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// How long a login check may take.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// Input to a running login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginInput {
    /// Key presses, already turned into terminal bytes.
    Keys(Vec<u8>),
    /// The person's terminal changed size.
    Resize {
        /// Rows.
        rows: u16,
        /// Columns.
        cols: u16,
    },
    /// Stop the login.
    Abort,
}

/// Ask the provider whether this profile is logged in.
pub async fn check(provider: &dyn Provider, ctx: &AgentContext) -> anyhow::Result<LoginStatus> {
    Ok(driver::check_login(provider, ctx, CHECK_TIMEOUT, CancellationToken::new()).await?)
}

/// Run the provider's interactive login in a `rows` × `cols` pseudo-terminal, copying its output
/// to `out` and `input` to it, for at most `timeout`. Then check the login.
pub async fn drive(
    provider: &dyn Provider,
    ctx: &AgentContext,
    (rows, cols): (u16, u16),
    mut input: mpsc::Receiver<LoginInput>,
    out: &mut (dyn Write + Send),
    timeout: Duration,
) -> anyhow::Result<(PtyOutcome, LoginStatus)> {
    let LoginSession {
        mut session,
        input: keys,
        mut output,
    } = driver::start_login(provider, ctx, rows, cols)?;
    let cancel = CancellationToken::new();
    let mut waiter = {
        let cancel = cancel.clone();
        tokio::spawn(async move { session.wait(Some(timeout), cancel).await })
    };
    let mut input_open = true;
    let mut output_open = true;
    let outcome = loop {
        tokio::select! {
            res = &mut waiter => break res??,
            chunk = output.recv(), if output_open => match chunk {
                Some(bytes) => {
                    out.write_all(&bytes)?;
                    out.flush()?;
                }
                None => output_open = false,
            },
            msg = input.recv(), if input_open => match msg {
                // A failed write means the program is gone; the waiter reports that.
                Some(LoginInput::Keys(bytes)) => {
                    let _ = keys.write(bytes).await;
                }
                Some(LoginInput::Resize { rows, cols }) => {
                    let _ = keys.resize(rows, cols);
                }
                Some(LoginInput::Abort) => cancel.cancel(),
                None => input_open = false,
            },
        }
    };
    // Show what the program printed last (the channel closes once the terminal is gone).
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(bytes) = output.recv().await {
            if out.write_all(&bytes).and_then(|()| out.flush()).is_err() {
                break;
            }
        }
    })
    .await;
    let status = check(provider, ctx).await?;
    Ok((outcome, status))
}

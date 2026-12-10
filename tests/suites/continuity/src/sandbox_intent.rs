// SPDX-License-Identifier: Apache-2.0

//! A disruption keeps each sandbox's running or stopped intent.
//!
//! Every disruption restarts the gateway, and a gateway that shuts down stops
//! the sandboxes it runs. When it comes back, it starts the running sandbox
//! again with a new PID 1 and the same SSH host key. It leaves the stopped
//! sandbox stopped.

use testkit::sdk::{SandboxPhase, SandboxRef};
use testkit::{Context, ResultExt as _};

use crate::probe::Probe;
use crate::scenario::{name, sandbox};

/// The seed SSH host key fingerprint, kernel boot ID, and PID 1 stat line.
const MARKER: &str = "/sandbox/.continuity-intent";
const READ_PROCESS_IDENTITY: &str = "cat /proc/sys/kernel/random/boot_id /proc/1/stat";

/// Creates a running sandbox that records its PID 1 identity and host key,
/// and a sandbox that is stopped.
#[testkit::test]
async fn seed(cx: &mut Context) -> testkit::Result {
    sandbox(cx, "stop")?.create_ready().await?.stop().await?;

    let running = sandbox(cx, "run")?.create_ready().await?;
    let fingerprint = host_key(&running.get().await?)?;
    let script =
        format!("{{ printf '%s\\n' \"$1\" && {READ_PROCESS_IDENTITY}; }} > \"$2\" && sync");
    running
        .exec(["sh", "-c", &script, "sh", &fingerprint, MARKER])
        .await?
        .success()
        .context("record the seed process identity and host key")?;
    Ok(())
}

/// The running sandbox has a new PID 1, it kept its host key, and the stopped
/// sandbox is still stopped.
#[testkit::test]
async fn verify(cx: &mut Context) -> testkit::Result {
    // Adopting tracks the sandboxes, so cleanup deletes them after this test.
    let running = cx
        .adopt(&name("run")?)
        .await
        .context("find the running sandbox")?;
    let stopped = cx
        .adopt(&name("stop")?)
        .await
        .context("find the stopped sandbox")?;
    let ready = running.wait_ready().await?;

    let script = format!("cat '{MARKER}' && {READ_PROCESS_IDENTITY}");
    let probe = running.exec(["sh", "-c", &script]).await?.success()?;
    let observed =
        Probe::parse(&probe.stdout).context(format!("read the probe output {:?}", probe.stdout))?;
    testkit::ensure!(
        observed.restarted(),
        "sandbox {} PID 1 did not restart across the disruption: {observed:?}",
        running.name()
    );
    let fingerprint = host_key(&ready)?;
    testkit::ensure!(
        fingerprint == observed.fingerprint,
        "sandbox {}'s host key changed from {} to {fingerprint}",
        running.name(),
        observed.fingerprint
    );

    // The running sandbox is ready, so the gateway has reconciled both.
    stopped
        .expect_listed(SandboxPhase::Stopped)
        .await
        .context("the sandbox stopped before the disruption")?;

    if cx.compute_driver().await? == "vm" {
        vm_support::ensure_token_live(&vm_support::StateDir::from_env()?, running.name())?;
    }
    Ok(())
}

/// A sandbox's SSH host key fingerprint.
fn host_key(sandbox: &SandboxRef) -> testkit::Result<String> {
    sandbox.host_key_fingerprint.clone().ok_or_else(|| {
        testkit::Error::msg(format!(
            "sandbox {} has no host key fingerprint",
            sandbox.name
        ))
    })
}

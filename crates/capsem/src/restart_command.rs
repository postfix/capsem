//! `capsem restart`: reboot a persistent session.
use crate::client::{self, ApiResponse, GatewayClient, ProvisionResponse, SessionInfo};
use crate::route_ids::resolve_session_route_id;
use anyhow::{Context, Result};
use capsem_api::StopResponse;

fn write_stop_warnings(stopped: &StopResponse, out: &mut dyn std::io::Write) {
    for warning in &stopped.warnings {
        // A closed terminal must not turn a finished stop into a failure.
        let _ = writeln!(out, "Warning: {warning}");
    }
}

pub(crate) async fn run(client: &GatewayClient, name: &str) -> Result<()> {
    client::validate_id(name)?;
    let session_id = resolve_session_route_id(client, name).await?;
    let info_resp: ApiResponse<SessionInfo> = client.get(&format!("/vms/{}/info", session_id)).await?;
    let info = info_resp.into_result()?;
    if !info.persistent {
        anyhow::bail!(
            "Cannot restart ephemeral session \"{}\". Only persistent sessions support restart.",
            name
        );
    }

    // Stop, then resume
    let stop_resp: ApiResponse<StopResponse> = client
        .post(&format!("/vms/{}/stop", session_id), &serde_json::json!({}))
        .await?;
    let stopped = stop_resp
        .into_result()
        .context("failed to stop session during restart")?;
    write_stop_warnings(&stopped, &mut std::io::stderr());
    let resp: ApiResponse<ProvisionResponse> = client
        .post(&format!("/vms/{}/resume", session_id), &serde_json::json!({}))
        .await?;
    let resumed = resp.into_result()?;
    println!("{}", resumed.id);
    Ok(())
}

#[cfg(test)]
mod tests;
